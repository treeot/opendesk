//! Whose rights file work for a viewer runs with.
//!
//! In the app that is the user who runs it. The sign-in service's host runs
//! as SYSTEM, which may open every file, and any user could leave a link in
//! their folders that sends it somewhere else. So there all file work a
//! viewer asks for, transfers included, runs on threads that act as the user
//! who is signed in, and not at all while nobody is.

use std::future::Future;

#[cfg(not(windows))]
mod platform {
    pub(super) fn runtime() -> Result<Option<tokio::runtime::Handle>, String> { Ok(None) }
    pub(super) fn as_this_process<T>(work: impl FnOnce() -> T) -> T { work() }
    pub(super) fn here(work: &mut dyn FnMut()) -> bool {
        work();
        true
    }
}

#[cfg(windows)]
mod platform {
    use std::{
        cell::Cell,
        os::windows::{ffi::OsStringExt, io::{AsRawHandle, FromRawHandle, OwnedHandle}},
        ptr::null_mut,
        sync::{Arc, Mutex, OnceLock},
    };
    use windows_sys::Win32::{
        Foundation::HANDLE,
        Security::{ImpersonateLoggedOnUser, RevertToSelf},
        System::{RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken}, Threading::GetCurrentProcessId},
        UI::Shell::GetUserProfileDirectoryW,
    };

    thread_local! {
        static USER: Cell<Option<usize>> = const { Cell::new(None) };
    }
    static RUNTIME: Mutex<Option<tokio::runtime::Runtime>> = Mutex::new(None);
    /// The token `RUNTIME` uses, open as long as this process runs.
    static TOKEN: OnceLock<Arc<OwnedHandle>> = OnceLock::new();

    fn become_user(token: usize) {
        // SAFETY: the token is never closed once a runtime uses it. If this
        // failed the thread would keep SYSTEM's rights, so nothing may go on.
        if unsafe { ImpersonateLoggedOnUser(token as HANDLE) } == 0 { std::process::abort(); }
    }

    /// The runtime whose threads act as the signed-in user, or `None` when
    /// this process is that user's own. A session only ever has one user, and
    /// the service starts a new host for each session.
    pub(super) fn runtime() -> Result<Option<tokio::runtime::Handle>, String> {
        if !crate::windows_service::is_service_host() { return Ok(None); }
        let mut saved = crate::lock_unpoisoned(&RUNTIME);
        if let Some(runtime) = &*saved { return Ok(Some(runtime.handle().clone())); }
        let nobody = || "Nobody is signed in to the other computer, so its files can't be used yet.".to_owned();
        let mut token: HANDLE = null_mut();
        let mut path = [0u16; 1024];
        let mut length = path.len() as u32;
        // SAFETY: out values of the right size; the token is owned at once.
        let token = unsafe {
            let mut session = 0;
            if ProcessIdToSessionId(GetCurrentProcessId(), &mut session) == 0 || WTSQueryUserToken(session, &mut token) == 0 { return Err(nobody()); }
            OwnedHandle::from_raw_handle(token.cast())
        };
        // SAFETY: as above.
        if unsafe { GetUserProfileDirectoryW(token.as_raw_handle().cast(), path.as_mut_ptr(), &mut length) } == 0 { return Err(nobody()); }
        let end = path.iter().position(|unit| *unit == 0).unwrap_or(path.len());
        // Where the file manager starts and uploads land.
        std::env::set_var("USERPROFILE", std::ffi::OsString::from_wide(&path[..end]));
        std::env::remove_var("HOME");
        let token = TOKEN.get_or_init(|| Arc::new(token)).clone();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .on_thread_start(move || {
                let token = token.as_raw_handle() as usize;
                become_user(token);
                USER.set(Some(token));
            })
            .build()
            .map_err(|error| error.to_string())?;
        let handle = runtime.handle().clone();
        *saved = Some(runtime);
        Ok(Some(handle))
    }

    pub(super) fn here(work: &mut dyn FnMut()) -> bool {
        match runtime() {
            Err(_) => return false,
            Ok(None) => {
                work();
                return true;
            }
            Ok(Some(_)) => {}
        }
        let Some(token) = TOKEN.get() else { return false };
        become_user(token.as_raw_handle() as usize);
        work();
        // SAFETY: no preconditions. The thread must not stay the user.
        if unsafe { RevertToSelf() } == 0 { std::process::abort(); }
        true
    }

    pub(super) fn as_this_process<T>(work: impl FnOnce() -> T) -> T {
        let Some(token) = USER.get() else { return work() };
        // SAFETY: undone below.
        unsafe { RevertToSelf(); }
        let done = work();
        become_user(token);
        done
    }
}

/// Whether file work is possible now; the error is for the viewer.
pub(crate) fn ready() -> Result<(), String> { platform::runtime().map(|_| ()) }

/// Run `work` on this thread with the rights file work gets. False if there
/// are none and it did not run.
pub(crate) fn here(work: &mut dyn FnMut()) -> bool { platform::here(work) }

/// Run a task with the rights file work gets. Check [`ready`] first: without
/// a user the task is dropped. Blocking work inside it belongs on
/// `tokio::task::spawn_blocking`, which keeps those rights.
pub(crate) fn spawn(task: impl Future<Output = ()> + Send + 'static) {
    match platform::runtime() {
        Ok(Some(runtime)) => { runtime.spawn(task); }
        Ok(None) => { tauri::async_runtime::spawn(task); }
        Err(error) => log::warn!("dropped file work: {error}"),
    }
}

/// Run blocking file work with the rights file work gets.
pub(crate) async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    match platform::runtime()? {
        Some(runtime) => runtime.spawn_blocking(work).await.map_err(|error| error.to_string()),
        None => tauri::async_runtime::spawn_blocking(work).await.map_err(|error| error.to_string()),
    }
}

/// For OpenDesk's own files, such as the audit log, from inside file work.
pub(crate) fn as_this_process<T>(work: impl FnOnce() -> T) -> T { platform::as_this_process(work) }
