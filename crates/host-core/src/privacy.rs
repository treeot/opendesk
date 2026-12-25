//! Privacy mode: during a session the host ignores its local keyboard and
//! mouse and blanks its physical screen, so someone at the host machine cannot
//! interfere or watch. The remote viewer still sees and controls the real
//! desktop, because the host's injected input and the captured frames are
//! unaffected.
//!
//! Safety: an active mode is a guard whose `Drop` restores everything, so a
//! session that ends for any reason (including a panic) never leaves the host
//! locked out or blanked.
//!
//! Only Windows is supported for now. `BlockInput` suppresses local input while
//! injected input keeps working, and a top-most black window marked
//! `WDA_EXCLUDEFROMCAPTURE` blanks the display locally without changing what the
//! capturer (and thus the viewer) sees. macOS and Linux have no equally clean
//! mechanism yet, so the feature is advertised off there.

/// Whether this platform can enter privacy mode.
pub fn available() -> bool {
    cfg!(windows)
}

/// An active privacy mode. Dropping it restores local input and the screen.
pub struct PrivacyMode {
    #[cfg(windows)]
    _inner: windows_impl::Active,
}

/// Turn privacy mode on. Returns a guard that restores on drop. On platforms
/// that do not support it this is an error and nothing changes.
pub fn enable() -> Result<PrivacyMode, String> {
    #[cfg(windows)]
    {
        Ok(PrivacyMode { _inner: windows_impl::Active::enter()? })
    }
    #[cfg(not(windows))]
    {
        Err("privacy mode is not supported on this platform".into())
    }
}

#[cfg(windows)]
mod windows_impl {
    use crate::desktop::{follow, follow_here, Follow, InputDesktop};
    use std::{sync::mpsc, time::Duration};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM, COLORREF};
    use windows::Win32::Graphics::Gdi::{CreateSolidBrush, GetStockObject, BLACK_BRUSH, HBRUSH};
    use windows::Win32::UI::Input::KeyboardAndMouse::BlockInput;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetSystemMetrics,
        PostMessageW, PostQuitMessage, RegisterClassW, SetWindowDisplayAffinity, ShowWindow, TranslateMessage,
        HWND_TOPMOST, MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        SW_SHOW, WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WM_DESTROY, WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
    };
    use windows::core::{w, PCWSTR};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;

    /// How soon the mode follows Windows to another desktop.
    const FOLLOW_EVERY: Duration = Duration::from_millis(250);

    /// An active privacy mode on Windows: local input blocked and a black,
    /// capture-excluded cover shown. Dropping it undoes both.
    ///
    /// Windows only lets the thread that blocked input unblock it, and ends
    /// the block itself for Ctrl+Alt+Del and other desktops, so one thread
    /// does both and follows the desktop. It has no windows, which would tie
    /// it to one; the cover has a thread of its own.
    pub(super) struct Active {
        stop: Option<mpsc::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    struct Cover {
        hwnd: isize,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Active {
        pub(super) fn enter() -> Result<Self, String> {
            let (ready_tx, ready_rx) = mpsc::channel();
            let (stop, stop_rx) = mpsc::channel();
            let thread = std::thread::Builder::new()
                .name("opendesk-privacy".into())
                .spawn(move || keep(&ready_tx, &stop_rx))
                .map_err(|error| error.to_string())?;
            let active = Self { stop: Some(stop), thread: Some(thread) };
            ready_rx.recv().map_err(|_| "the privacy thread stopped".to_owned())??;
            Ok(active)
        }
    }

    impl Drop for Active {
        fn drop(&mut self) {
            drop(self.stop.take());
            if let Some(thread) = self.thread.take() { let _ = thread.join(); }
        }
    }

    fn block(on: bool) -> Result<(), String> {
        // SAFETY: a plain Win32 call; injected input (SendInput) is
        // unaffected, and input unblocks if this process exits.
        unsafe { BlockInput(on) }.map_err(|error| format!("could not block local input: {error}"))
    }

    fn show_cover() -> Option<Cover> {
        Cover::show().inspect_err(|error| log::warn!("privacy mode: screen cover failed ({error}); local input is still blocked")).ok()
    }

    /// Holds the mode until `stop` closes.
    fn keep(ready: &mpsc::Sender<Result<(), String>>, stop: &mpsc::Receiver<()>) {
        let mut desktop = crate::windows_service::helper_active().then(InputDesktop::new);
        if let Some(desktop) = &mut desktop { follow(desktop, || {}); }
        // Block local input first: this is the essential, reliable part.
        if let Err(error) = block(true) {
            let _ = ready.send(Err(error));
            return;
        }
        let mut cover = show_cover();
        let _ = ready.send(Ok(()));
        while stop.recv_timeout(FOLLOW_EVERY) == Err(mpsc::RecvTimeoutError::Timeout) {
            let Some(desktop) = &mut desktop else { continue };
            let moved = follow(desktop, || if let Some(cover) = cover.take() { cover.close(); });
            if moved == Follow::Moved {
                if let Err(error) = block(true) { log::warn!("privacy mode: {error}"); }
                cover = show_cover();
            }
        }
        if let Some(cover) = cover { cover.close(); }
        let _ = block(false);
    }

    impl Cover {
        fn show() -> Result<Self, String> {
            let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();
            let thread = std::thread::Builder::new()
                .name("opendesk-privacy-cover".into())
                .spawn(move || cover_thread(&ready_tx))
                .map_err(|error| error.to_string())?;
            match ready_rx.recv() {
                Ok(Ok(hwnd)) => Ok(Self { hwnd, thread: Some(thread) }),
                Ok(Err(error)) => { let _ = thread.join(); Err(error) }
                Err(_) => { let _ = thread.join(); Err("privacy cover thread stopped".into()) }
            }
        }

        fn close(mut self) {
            // SAFETY: ask the cover's message loop to close its window; the
            // thread then returns and the handle joins.
            unsafe {
                let _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        // Without this the thread would wait for messages forever.
        if msg == WM_DESTROY {
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn cover_thread(ready: &mpsc::Sender<Result<isize, String>>) {
        // Before there is a window, which keeps the thread where it is.
        follow_here();
        // SAFETY: standard window creation. The window owns its own message
        // loop on this thread; it is destroyed on WM_CLOSE from close().
        unsafe {
            let instance = match GetModuleHandleW(PCWSTR::null()) {
                Ok(instance) => instance,
                Err(error) => { let _ = ready.send(Err(error.to_string())); return; }
            };
            let class_name = w!("OpenDeskPrivacyCover");
            let brush: HBRUSH = {
                let solid = CreateSolidBrush(COLORREF(0));
                if solid.is_invalid() { HBRUSH(GetStockObject(BLACK_BRUSH).0) } else { solid }
            };
            let class = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: class_name,
                hbrBackground: brush,
                ..Default::default()
            };
            // Ignore a duplicate-class error from a previous mode on this run.
            let _atom = RegisterClassW(&class);
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            let hwnd = match CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW,
                class_name,
                w!("OpenDesk privacy"),
                WS_POPUP,
                x, y, width.max(1), height.max(1),
                None, None, Some(instance.into()), None,
            ) {
                Ok(hwnd) => hwnd,
                Err(error) => { let _ = ready.send(Err(error.to_string())); return; }
            };
            // Exclude the cover from capture so the viewer still sees the real
            // desktop while the local screen is black. If this fails the cover
            // would hide the viewer's view too, so bail and restore.
            if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_err() {
                let _ = DestroyWindow(hwnd);
                let _ = ready.send(Err("could not exclude the cover from capture".into()));
                return;
            }
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = set_topmost(hwnd);
            let _ = ready.send(Ok(hwnd.0 as isize));

            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }

    // Keep the cover above other top-most windows without pulling in extra
    // imports at the call site.
    unsafe fn set_topmost(hwnd: HWND) -> windows::core::Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOMOVE, SWP_NOSIZE, SWP_NOACTIVATE};
        SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE)
    }
}
