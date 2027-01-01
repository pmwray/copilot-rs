//! The tray icon and the global keyboard shortcut (Windows).
//!
//! A hidden window on a thread of its own owns both: the icon next to the
//! clock, whose clicks and menu entries come back as [`TrayCommand`]s on a
//! channel, and the Alt+Space hotkey that summons the chat. On other systems
//! nothing starts and the channel stays silent.

use flume::Receiver;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    /// Left click on the tray icon, or the global shortcut (Alt+Space): show
    /// the floating window, or hide it if it is already showing.
    Toggle,
    /// "Show Copilot" in the tray menu: bring the floating window up.
    Show,
    /// Quit from the tray menu.
    Quit,
}

/// Start the tray icon and the shortcut. Returns the channel they send on.
pub fn spawn() -> Receiver<TrayCommand> {
    platform::spawn()
}

/// End the tray thread and remove the icon, before the app exits.
pub fn shutdown() {
    platform::shutdown();
}

/// Hide or show a window by its native handle.
pub fn show_window(hwnd: isize, visible: bool) {
    platform::show(hwnd, visible);
}

/// Keep a window above the other windows, or let it go back under them.
pub fn set_topmost(hwnd: isize, on: bool) {
    platform::set_topmost(hwnd, on);
}

#[cfg(windows)]
mod platform {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicIsize, Ordering};

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MOD_ALT, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey, VK_SPACE,
    };
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW, HWND_NOTOPMOST, HWND_TOPMOST, LoadIconW,
        MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SW_HIDE, SW_SHOWNORMAL, SetForegroundWindow, SetWindowPos, ShowWindow,
        TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WNDCLASSEXW,
        WM_APP, WM_CLOSE, WM_DESTROY, WM_HOTKEY, WM_LBUTTONUP, WM_RBUTTONUP,
    };

    use super::TrayCommand;

    const TRAY_MESSAGE: u32 = WM_APP + 1;
    const TRAY_ID: u32 = 1;
    const HOTKEY_ID: i32 = 1;
    const MENU_SHOW: u32 = 1;
    const MENU_QUIT: u32 = 2;

    static COMMANDS: OnceLock<flume::Sender<TrayCommand>> = OnceLock::new();
    static TRAY_WINDOW: AtomicIsize = AtomicIsize::new(0);

    pub fn spawn() -> flume::Receiver<TrayCommand> {
        let (tx, rx) = flume::unbounded();
        if COMMANDS.set(tx).is_err() {
            return rx;
        }
        let _ = std::thread::Builder::new()
            .name("copilot-tray".into())
            .spawn(run);
        rx
    }

    pub fn shutdown() {
        let hwnd = TRAY_WINDOW.swap(0, Ordering::SeqCst);
        if hwnd != 0 {
            // SAFETY: the handle was stored after the window was created.
            unsafe {
                PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
            }
        }
    }

    fn run() {
        // SAFETY: plain Win32 calls; the window lives until the thread ends.
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class_name = wide("CopilotTrayWindow");
            let window_class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: class_name.as_ptr(),
                ..std::mem::zeroed()
            };
            if RegisterClassExW(&window_class) == 0 {
                log::warn!("couldn't register the tray window class");
                return;
            }
            let title = wide("Copilot");
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                log::warn!("couldn't create the tray window");
                return;
            }
            TRAY_WINDOW.store(hwnd as isize, Ordering::SeqCst);

            if RegisterHotKey(hwnd, HOTKEY_ID, MOD_ALT | MOD_NOREPEAT, VK_SPACE as u32) == 0 {
                log::warn!("couldn't register the Alt+Space shortcut");
            }

            let mut data: NOTIFYICONDATAW = std::mem::zeroed();
            data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = hwnd;
            data.uID = TRAY_ID;
            data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
            data.uCallbackMessage = TRAY_MESSAGE;
            // The app's own icon (resource 1); the stock one if it is missing.
            let mut icon = LoadIconW(instance, 1 as *const u16);
            if icon.is_null() {
                icon = LoadIconW(std::ptr::null_mut(), 32512 as *const u16);
            }
            data.hIcon = icon;
            for (slot, unit) in data.szTip.iter_mut().zip("Copilot".encode_utf16()) {
                *slot = unit;
            }
            if Shell_NotifyIconW(NIM_ADD, &data) == 0 {
                log::warn!("couldn't add the tray icon");
            }

            let mut message: MSG = std::mem::zeroed();
            while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            Shell_NotifyIconW(NIM_DELETE, &data);
        }
    }

    // SAFETY: only called with the tray window's own messages.
    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_HOTKEY => {
                if wparam == HOTKEY_ID as usize {
                    send(TrayCommand::Toggle);
                }
                0
            }
            TRAY_MESSAGE => {
                // The low word of lparam is the mouse message.
                match (lparam as u32) & 0xFFFF {
                    WM_LBUTTONUP => send(TrayCommand::Toggle),
                    // SAFETY: `hwnd` is the tray window this procedure belongs to.
                    WM_RBUTTONUP => unsafe { show_menu(hwnd) },
                    _ => {}
                }
                0
            }
            WM_CLOSE => {
                // SAFETY: destroying our own window; WM_DESTROY cleans up below.
                unsafe {
                    DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                // SAFETY: removing the icon and hotkey that were added in `run`.
                unsafe {
                    let mut data: NOTIFYICONDATAW = std::mem::zeroed();
                    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                    data.hWnd = hwnd;
                    data.uID = TRAY_ID;
                    Shell_NotifyIconW(NIM_DELETE, &data);
                    UnregisterHotKey(hwnd, HOTKEY_ID);
                    PostQuitMessage(0);
                }
                0
            }
            // SAFETY: the window's own procedure, as the system expects.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    // SAFETY: `hwnd` is the tray window.
    unsafe fn show_menu(hwnd: HWND) {
        // SAFETY: plain menu calls, all freed before returning.
        unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            let show = wide("Show Copilot");
            let quit = wide("Quit");
            AppendMenuW(menu, MF_STRING, MENU_SHOW as usize, show.as_ptr());
            AppendMenuW(menu, MF_STRING, MENU_QUIT as usize, quit.as_ptr());
            let mut point = POINT { x: 0, y: 0 };
            GetCursorPos(&mut point);
            // Without this the menu stays up when the user clicks elsewhere.
            SetForegroundWindow(hwnd);
            let chosen = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                point.x,
                point.y,
                0,
                hwnd,
                std::ptr::null(),
            );
            DestroyMenu(menu);
            match chosen as u32 {
                MENU_SHOW => send(TrayCommand::Show),
                MENU_QUIT => send(TrayCommand::Quit),
                _ => {}
            }
        }
    }

    fn send(command: TrayCommand) {
        if let Some(tx) = COMMANDS.get() {
            let _ = tx.send(command);
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn show(hwnd: isize, visible: bool) {
        // SAFETY: the handle came from a live window.
        unsafe {
            ShowWindow(hwnd as HWND, if visible { SW_SHOWNORMAL } else { SW_HIDE });
        }
    }

    pub fn set_topmost(hwnd: isize, on: bool) {
        // SAFETY: the handle came from a live window.
        unsafe {
            SetWindowPos(
                hwnd as HWND,
                if on { HWND_TOPMOST } else { HWND_NOTOPMOST },
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::TrayCommand;

    pub fn spawn() -> flume::Receiver<TrayCommand> {
        let (_tx, rx) = flume::bounded(1);
        rx
    }

    pub fn shutdown() {}

    pub fn show(_hwnd: isize, _visible: bool) {}

    pub fn set_topmost(_hwnd: isize, _on: bool) {}
}
