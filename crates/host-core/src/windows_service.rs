//! Small Windows-only hooks for the SYSTEM-launched host and for asking the
//! user for administrator rights.

use std::path::Path;
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, LocalFree, ERROR_CANCELLED, HANDLE, HLOCAL, WAIT_EVENT, WAIT_OBJECT_0};
use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::CreateDirectoryW;
use windows::Win32::System::Threading::{CreateEventW, GetExitCodeProcess, WaitForMultipleObjects, WaitForSingleObject, INFINITE};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

/// The service marks its child with this variable. Environment variables are
/// inherited by the child and avoid treating an ordinary signed-in host as a
/// secure-desktop host.
pub fn helper_active() -> bool {
    std::env::var_os("OPENDESK_SERVICE_HOST").is_some_and(|value| value == "1")
}

fn wide(text: &str) -> Vec<u16> { text.encode_utf16().chain(std::iter::once(0)).collect() }

/// Creates `path`, owned by Administrators and readable and writable only by
/// them and SYSTEM, inheriting nothing, so no unelevated program can add or
/// swap files in it. Fails if anything has that name already.
pub fn create_private_dir(path: &Path) -> Result<(), String> {
    let sddl = wide("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
    let name = wide(&path.to_string_lossy());
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: NUL-terminated SDDL; the descriptor is freed below.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), 1, &mut descriptor, None).map_err(|error| error.to_string())?;
        let attributes = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: descriptor.0, bInheritHandle: false.into() };
        let created = CreateDirectoryW(PCWSTR(name.as_ptr()), Some(&attributes));
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        created.map_err(|error| format!("could not create {}: {error}", path.display()))
    }
}

/// Why asking for administrator rights failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevationError {
    /// The user said no to Windows' administrator prompt.
    Declined,
    Failed(String),
}

/// A program running as administrator after the user agreed to it.
pub struct Elevated(HANDLE);

// SAFETY: a process handle can be used from any thread.
unsafe impl Send for Elevated {}

impl Drop for Elevated {
    fn drop(&mut self) {
        // SAFETY: this owns the handle.
        unsafe { let _ = CloseHandle(self.0); }
    }
}

/// Set by the elevated program once it is ready, through this process: it
/// may belong to another account, which couldn't open a named one.
pub struct Signal(HANDLE);

// SAFETY: an event handle can be used from any thread.
unsafe impl Send for Signal {}

impl Drop for Signal {
    fn drop(&mut self) {
        // SAFETY: this owns the handle.
        unsafe { let _ = CloseHandle(self.0); }
    }
}

impl Signal {
    pub fn new() -> Result<Self, String> {
        // SAFETY: an unnamed event with default security.
        unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map(Self).map_err(|error| error.to_string())
    }

    /// The handle's value in this process.
    pub fn value(&self) -> u64 { self.0 .0 as usize as u64 }
}

/// What came first while waiting for the elevated program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    Signalled,
    Ended,
    TimedOut,
}

impl Elevated {
    pub fn wait_for(&self, signal: &Signal, limit: Duration) -> Waited {
        // SAFETY: both handles are open.
        let first = unsafe { WaitForMultipleObjects(&[signal.0, self.0], false, limit.as_millis() as u32) };
        match first {
            WAIT_OBJECT_0 => Waited::Signalled,
            WAIT_EVENT(1) => Waited::Ended,
            _ => Waited::TimedOut,
        }
    }

    /// Waits for it to finish and returns its exit code.
    pub fn wait(self) -> Result<u32, ElevationError> {
        let mut code = 1u32;
        // SAFETY: the handle is open until `self` goes.
        let done = unsafe { WaitForSingleObject(self.0, INFINITE) == WAIT_OBJECT_0 && GetExitCodeProcess(self.0, &mut code).is_ok() };
        if done { Ok(code) } else { Err(ElevationError::Failed("lost track of the installer".into())) }
    }
}

/// Runs `program` with `parameters` as administrator. Windows asks the user;
/// this returns once they have answered.
pub fn start_elevated(program: &Path, parameters: &str) -> Result<Elevated, ElevationError> {
    let (verb, file, parameters) = (wide("runas"), wide(&program.to_string_lossy()), wide(parameters));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: every string outlives the call.
    if let Err(error) = unsafe { ShellExecuteExW(&mut info) } {
        if error.code() == ERROR_CANCELLED.to_hresult() {
            return Err(ElevationError::Declined);
        }
        return Err(ElevationError::Failed(error.to_string()));
    }
    if info.hProcess.is_invalid() {
        return Err(ElevationError::Failed("Windows started no process".into()));
    }
    Ok(Elevated(info.hProcess))
}

/// [`start_elevated`], then wait for it. Returns its exit code.
pub fn run_elevated(program: &Path, parameters: &str) -> Result<u32, ElevationError> {
    start_elevated(program, parameters)?.wait()
}
