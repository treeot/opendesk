//! The Windows side of the sign-in service: its folder, the elevated helper,
//! and the service process, which starts this program as SYSTEM in the
//! console session.

use super::{
    setup::{clear_state, exit, helper_outcome, helper_task, note_start, only_administrators, pack, protected, undo_sas_policy, unpack, with_sas_policy, write_state, HelperTask, Installed, Order, PolicyValue, Proof, Relaunch, ServiceRecord, Setup, MAX_FILE, SECRETS_FILE, SETUP_ARG, VERSION_ARG},
    HelperError,
};
use crate::{
    config::{ConfigStore, CONFIG_FILE},
    unattended::{check_config, use_machine_store, MachineStore},
};
use host_core::{
    secure_attention::{use_broker, Broker, SasPolicy, SecureAttentionError},
    windows_service::{create_private_dir, run_elevated, start_elevated, Elevated, ElevationError, Signal, Waited},
};
use std::{
    ffi::{c_void, OsStr, OsString},
    fs, io,
    io::Read,
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{mpsc, Arc, OnceLock},
    time::{Duration, Instant},
};
use windows_service::{
    service::{UserEventCode, Service, ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode, ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType},
    service_control_handler::{self, ServiceControlHandlerResult},
    service_manager::{ServiceManager, ServiceManagerAccess},
};
use windows_sys::Win32::{
    Foundation::{DuplicateHandle, GetLastError, LocalFree, ERROR_FILE_NOT_FOUND, ERROR_GEN_FAILURE, ERROR_NOT_ALL_ASSIGNED, ERROR_REQUEST_REFUSED, ERROR_SERVICE_DOES_NOT_EXIST, HANDLE, WAIT_OBJECT_0},
    Security::{
        Authorization::{ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SE_FILE_OBJECT},
        AdjustTokenPrivileges, CreateWellKnownSid, DuplicateTokenEx, LookupPrivilegeValueW, SecurityImpersonation, SetTokenInformation, TokenOwner, TokenPrimary, TokenSessionId, WinBuiltinAdministratorsSid, DACL_SECURITY_INFORMATION,
        OWNER_SECURITY_INFORMATION, LUID_AND_ATTRIBUTES, SECURITY_MAX_SID_SIZE, SE_DEBUG_NAME, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_ALL_ACCESS, TOKEN_OWNER,
    },
    Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL},
    System::{
        Com::CoTaskMemFree,
        LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
        RemoteDesktop::WTSGetActiveConsoleSessionId,
        Threading::{CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess, OpenProcess, OpenProcessToken, TerminateProcess, WaitForSingleObject, CREATE_UNICODE_ENVIRONMENT, EVENT_MODIFY_STATE, PROCESS_DUP_HANDLE, PROCESS_INFORMATION, PROCESS_SYNCHRONIZE, STARTUPINFOW, SetEvent},
    },
    UI::Shell::{FOLDERID_ProgramData, SHGetKnownFolderPath},
};

const SERVICE_NAME: &str = "OpenDeskSignIn";
const SERVICE_ARG: &str = "--opendesk-service";
/// Followed by the service's process ID.
const HOST_ARG: &str = "--opendesk-service-host";
const EXE: &str = "OpenDesk.exe";
/// How long the helper waits for the app to finish joining.
const JOIN_LIMIT: Duration = Duration::from_secs(10 * 60);
/// How long the approved helper may take to say it is there.
const READY_LIMIT: Duration = Duration::from_secs(60);
const STOP_LIMIT: Duration = Duration::from_secs(30);

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> { text.as_ref().encode_wide().chain(std::iter::once(0)).collect() }

/// Reads a NUL-terminated string Windows allocated.
unsafe fn from_wide(text: *const u16) -> OsString {
    let length = (0..).take_while(|&index| *text.add(index) != 0).count();
    std::os::windows::ffi::OsStringExt::from_wide(std::slice::from_raw_parts(text, length))
}

fn args() -> Vec<OsString> { std::env::args_os().skip(1).collect() }

/// Whether this process is the host the service started.
pub(crate) fn is_service_host() -> bool { std::env::args_os().nth(1).is_some_and(|arg| arg == HOST_ARG) }

// ---- encryption ----

/// Windows' data protection with the machine scope: any program on this
/// computer can undo it, so it only guards against reading the disk
/// elsewhere. Who may read or replace a file is up to its permissions and
/// the helper's checks.
mod dpapi {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_LOCAL_MACHINE, CRYPT_INTEGER_BLOB};

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
    }

    fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        // SAFETY: Windows filled `out` with a buffer this frees once.
        unsafe {
            let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            LocalFree(out.pbData.cast());
            bytes
        }
    }

    pub(super) fn seal(plain: &[u8]) -> Option<Vec<u8>> {
        let (input, mut out) = (blob(plain), CRYPT_INTEGER_BLOB::default());
        // SAFETY: `input` outlives the call and `out` is an out struct.
        let ok = unsafe { CryptProtectData(&input, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_LOCAL_MACHINE, &mut out) };
        (ok != 0).then(|| take(out))
    }

    pub(super) fn unseal(sealed: &[u8]) -> Option<Vec<u8>> {
        let (input, mut out) = (blob(sealed), CRYPT_INTEGER_BLOB::default());
        // SAFETY: as above.
        let ok = unsafe { CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_LOCAL_MACHINE, &mut out) };
        (ok != 0).then(|| take(out))
    }
}

// ---- the service's folder ----

/// `%ProgramData%\OpenDesk`, from Windows itself: a user can change the
/// environment variables of what they start as administrator.
fn folder() -> Result<PathBuf, String> {
    let mut path = null_mut();
    // SAFETY: `path` is an out pointer, freed once whatever the result.
    let program_data = unsafe {
        let result = SHGetKnownFolderPath(&FOLDERID_ProgramData, 0, null_mut(), &mut path);
        let folder = (result >= 0 && !path.is_null()).then(|| PathBuf::from(from_wide(path)));
        CoTaskMemFree(path.cast());
        folder
    };
    Ok(program_data.ok_or("Windows has no ProgramData folder")?.join("OpenDesk"))
}

fn exe_in(folder: &Path) -> PathBuf { folder.join("bin").join(EXE) }

/// The owner and permissions of `path` itself, which must not be a link.
fn permissions(path: &Path) -> Result<String, String> {
    let failed = |what: &str| format!("{what} {}: {}", path.display(), io::Error::last_os_error());
    let name = wide(path);
    // SAFETY: a NUL-terminated name and correctly sized out values; the
    // handle, descriptor and string are each freed once.
    unsafe {
        let handle = CreateFileW(name.as_ptr(), READ_CONTROL | FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, null_mut());
        if handle.addr() == usize::MAX { return Err(failed("could not open")); }
        let file = fs::File::from(OwnedHandle::from_raw_handle(handle.cast()));
        let attributes = file.metadata().map_err(|error| error.to_string())?.file_attributes();
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 { return Err(format!("{} is a link", path.display())); }
        let mut descriptor: *mut c_void = null_mut();
        let parts = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        if GetSecurityInfo(file.as_raw_handle().cast(), SE_FILE_OBJECT, parts, null_mut(), null_mut(), null_mut(), null_mut(), &mut descriptor) != 0 { return Err(failed("could not read the permissions of")); }
        let mut text = null_mut();
        let converted = ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor, 1, parts, &mut text, null_mut());
        LocalFree(descriptor);
        if converted == 0 { return Err(failed("could not read the permissions of")); }
        let sddl = from_wide(text).to_string_lossy().into_owned();
        LocalFree(text.cast());
        Ok(sddl)
    }
}

/// Whether only SYSTEM and Administrators can change `path` and everything
/// in it. Anyone may create folders in ProgramData, so one that is already
/// there proves nothing.
fn check_tree(path: &Path, depth: u32) -> Result<(), String> {
    let sddl = permissions(path)?;
    if !only_administrators(&sddl) || (depth == 0 && !protected(&sddl)) { return Err(format!("others can change {}", path.display())); }
    if !fs::symlink_metadata(path).map_err(|error| error.to_string())?.is_dir() {
        return if depth == 0 { Err(format!("{} is not a folder", path.display())) } else { Ok(()) };
    }
    if depth > 8 { return Err(format!("{} has too many folders in it", path.display())); }
    for entry in fs::read_dir(path).map_err(|error| error.to_string())? {
        check_tree(&entry.map_err(|error| error.to_string())?.path(), depth + 1)?;
    }
    Ok(())
}

/// Make sure the folder is there and private. One that isn't private is
/// moved out of the way with all it holds, and nothing in it is used.
fn prepare_folder(folder: &Path) -> Result<(), String> {
    match fs::symlink_metadata(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
        Ok(_) => match check_tree(folder, 0) {
            Ok(()) => return Ok(()),
            Err(reason) => {
                log::warn!("not using the folder that was there: {reason}");
                let aside = folder.with_file_name(format!("OpenDesk.untrusted-{:08x}", rand::random::<u32>()));
                fs::rename(folder, aside).map_err(|error| error.to_string())?;
            }
        },
    }
    create_private_dir(folder)
}

/// This program's file. While it is open nobody can change, rename or
/// replace it, so the helper opens it first thing and copies from it later.
fn hold_program() -> io::Result<fs::File> { fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(std::env::current_exe()?) }

/// Copy this program into the folder. The app itself is often installed
/// where the user can change it, which SYSTEM must never run.
fn copy_program(mut from: &fs::File, folder: &Path) -> io::Result<()> {
    let target = exe_in(folder);
    fs::create_dir_all(folder.join("bin"))?;
    let new = target.with_extension("new");
    let mut to = fs::File::create(&new)?;
    io::copy(&mut from, &mut to)?;
    to.sync_all()?;
    drop(to);
    // The service's host was only just stopped and can hold on to it.
    patiently(|| fs::rename(&new, &target))
}

fn patiently<T>(mut work: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..40 {
        if let Ok(done) = work() { return Ok(done); }
        std::thread::sleep(Duration::from_millis(250));
    }
    work()
}

// ---- the service as Windows knows it ----

fn open_service(access: ServiceAccess) -> Result<Option<Service>, String> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).map_err(|error| error.to_string())?;
    match manager.open_service(SERVICE_NAME, access) {
        Ok(service) => Ok(Some(service)),
        Err(windows_service::Error::Winapi(error)) if error.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) fn installed() -> Result<Option<Installed>, String> {
    let Some(service) = open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG)? else { return Ok(None) };
    let state = service.query_status().map_err(|error| error.to_string())?.current_state;
    let command = service.query_config().map_err(|error| error.to_string())?.executable_path;
    let running = matches!(state, ServiceState::Running | ServiceState::StartPending);
    Ok(Some(Installed::from_command(running, &command.to_string_lossy(), &exe_in(&folder()?).to_string_lossy())))
}

fn wait_for(service: &Service, wanted: ServiceState, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        if service.query_status().is_ok_and(|status| status.current_state == wanted) { return true; }
        if start.elapsed() >= limit { return false; }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Stop the service, which ends its host too. True if it isn't running.
fn stop(service: &Service) -> bool {
    if service.query_status().is_ok_and(|status| status.current_state == ServiceState::Stopped) { return true; }
    let _ = service.stop();
    wait_for(service, ServiceState::Stopped, STOP_LIMIT)
}

/// Add or change the service so it starts the private copy of this program.
fn register(folder: &Path, setup: &Setup) -> Result<Service, windows_service::Error> {
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::START | ServiceAccess::STOP | ServiceAccess::CHANGE_CONFIG;
    let info = ServiceInfo {
        name: SERVICE_NAME.into(),
        display_name: "OpenDesk sign-in service".into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe_in(folder),
        launch_arguments: vec![SERVICE_ARG.into(), VERSION_ARG.into(), setup.app_version.clone().into(), SETUP_ARG.into(), setup.setup_id.clone().into()],
        dependencies: Vec::new(),
        account_name: None,
        account_password: None,
    };
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)?;
    let service = match manager.open_service(SERVICE_NAME, access) {
        Ok(service) => {
            service.change_config(&info)?;
            service
        }
        Err(_) => manager.create_service(&info, access)?,
    };
    let _ = service.set_description("Lets people you allowed connect to this computer before anyone signs in to Windows.");
    Ok(service)
}

// ---- the elevated helper ----

fn elevation(error: ElevationError) -> HelperError {
    match error {
        ElevationError::Declined => HelperError::Declined,
        ElevationError::Failed(reason) => HelperError::Failed(format!("Windows couldn't start the setup as administrator: {reason}")),
    }
}

fn outcome(code: Result<u32, ElevationError>) -> Result<(), HelperError> { helper_outcome(code.map_err(elevation)?).map_err(HelperError::Failed) }

fn this_program() -> Result<PathBuf, HelperError> { std::env::current_exe().map_err(|error| HelperError::Failed(error.to_string())) }

fn transfer_file() -> PathBuf { std::env::temp_dir().join(format!("opendesk-service-{:016x}.bin", rand::random::<u64>())) }

/// `approved` runs once the user has agreed and the helper has started.
pub(crate) fn apply(order: &Order, approved: impl FnOnce()) -> Result<(), HelperError> {
    let (bytes, proof) = pack(order, None, dpapi::seal).map_err(HelperError::Failed)?;
    let file = transfer_file();
    fs::write(&file, bytes).map_err(|error| HelperError::Failed(format!("The settings couldn't be handed over: {error}")))?;
    let code = this_program().map(|program| start_elevated(&program, &HelperTask::Apply { file: file.clone(), proof }.arguments()).and_then(|helper| {
        approved();
        helper.wait()
    }));
    let _ = fs::remove_file(&file);
    outcome(code?)
}

pub(crate) fn remove() -> Result<(), HelperError> { outcome(run_elevated(&this_program()?, &HelperTask::Remove.arguments())) }

/// A helper the user approved, waiting to hear how the join went.
pub(crate) struct Joining {
    helper: Option<Elevated>,
    file: PathBuf,
    key: [u8; 32],
}

pub(crate) fn begin_join() -> Result<Joining, HelperError> {
    let mut key = [0; 32];
    rand::fill(&mut key);
    let file = transfer_file();
    let ready = Signal::new().map_err(HelperError::Failed)?;
    let task = HelperTask::Join { file: file.clone(), proof: Proof::Key(key), app: std::process::id(), ready: ready.value() };
    let helper = start_elevated(&this_program()?, &task.arguments()).map_err(elevation)?;
    // The device only joins once the helper is known to be waiting.
    match helper.wait_for(&ready, READY_LIMIT) {
        Waited::Signalled => Ok(Joining { helper: Some(helper), file, key }),
        Waited::Ended => {
            outcome(helper.wait())?;
            Err(HelperError::Failed("The administrator's part of OpenDesk stopped early, so nothing was changed. Try again.".into()))
        }
        Waited::TimedOut => {
            // Tells it to leave everything alone, should it still turn up.
            drop(Joining { helper: Some(helper), file, key });
            Err(HelperError::Failed("The administrator's part of OpenDesk didn't answer, so nothing was changed. Try again.".into()))
        }
    }
}

impl Joining {
    /// The helper looks for the file all the time, so it appears whole.
    fn send(&self, order: &Order) -> Result<(), String> {
        let (bytes, _) = pack(order, Some(&self.key), dpapi::seal)?;
        crate::config::write_atomic(&self.file, &bytes).map_err(|error| format!("The settings couldn't be handed over: {error}"))
    }

    pub(crate) fn finish(mut self, order: &Order) -> Result<(), HelperError> {
        let sent = self.send(order);
        // Not sent: the helper gives up by itself and turns the service off.
        let Some(helper) = self.helper.take() else { return Ok(()) };
        let done = sent.map_err(HelperError::Failed).and_then(|()| outcome(helper.wait()));
        let _ = fs::remove_file(&self.file);
        done
    }
}

impl Drop for Joining {
    fn drop(&mut self) {
        let Some(helper) = self.helper.take() else { return };
        if let Err(error) = self.send(&Order::Nothing) { log::warn!("{error}"); }
        let file = self.file.clone();
        std::thread::spawn(move || {
            let _ = helper.wait();
            let _ = fs::remove_file(file);
        });
    }
}

/// Run the elevated half, or the uninstaller's, if this process was started
/// for it. Returns its exit code; `None` for a normal launch.
pub(crate) fn run_helper(args: &[OsString]) -> Option<i32> {
    let task = match helper_task(args)? {
        Ok(task) => task,
        Err(()) => return Some(exit::USAGE),
    };
    own_as_administrators();
    let program = hold_program();
    Some(match task {
        HelperTask::Apply { file, proof } => match read_order(&file, &proof) {
            Some(order) => carry_out(order, program),
            None => exit::BAD_FILE,
        },
        HelperTask::Join { file, proof, app, ready } => {
            // The app hasn't joined yet, and won't without hearing from here.
            let Some(app) = greet_app(app, ready) else { return Some(exit::NO_APP) };
            match wait_for_order(&file, &proof, &app) {
                Some(order) => carry_out(order, program),
                // The app may have joined, so the service can't stay as it was.
                None => { turn_off(); exit::ABANDONED }
            }
        }
        HelperTask::Remove => remove_service(),
        HelperTask::Uninstall => uninstall(),
        HelperTask::Owned => if owned() { exit::OWNED } else { exit::OK },
    })
}

/// What this process creates belongs to the Administrators group, not to the
/// person in it, whose other programs run without its rights.
fn own_as_administrators() {
    let mut sid = [0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = sid.len() as u32;
    let mut token: HANDLE = null_mut();
    // SAFETY: the SID and the owner struct outlive the calls that use them.
    unsafe {
        if CreateWellKnownSid(WinBuiltinAdministratorsSid, null_mut(), sid.as_mut_ptr().cast(), &mut size) == 0 { return; }
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_DEFAULT, &mut token) == 0 { return; }
        let _token = OwnedHandle::from_raw_handle(token.cast());
        let owner = TOKEN_OWNER { Owner: sid.as_mut_ptr().cast() };
        SetTokenInformation(token, TokenOwner, (&raw const owner).cast(), size_of::<TOKEN_OWNER>() as u32);
    }
}

/// Reads the file once, into memory, so what was checked is what is used.
fn read_order(file: &Path, proof: &Proof) -> Option<Order> {
    let file = fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(file).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 { return None; }
    let mut bytes = Vec::new();
    file.take(MAX_FILE as u64 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > MAX_FILE { return None; }
    unpack(&bytes, proof, dpapi::unseal)
}

/// The administrator may have another account than the app's user, whose
/// processes even administrators can't open without this privilege.
fn allow_other_users_processes() {
    let mut token: HANDLE = null_mut();
    // SAFETY: the token is owned right away, and the struct outlives the call.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token) == 0 { return; }
        let _token = OwnedHandle::from_raw_handle(token.cast());
        let mut privileges = TOKEN_PRIVILEGES { PrivilegeCount: 1, Privileges: [LUID_AND_ATTRIBUTES { Attributes: SE_PRIVILEGE_ENABLED, ..Default::default() }] };
        if LookupPrivilegeValueW(null(), SE_DEBUG_NAME, &mut privileges.Privileges[0].Luid) == 0 { return; }
        // Succeeds without doing it if the account hasn't got the privilege.
        if AdjustTokenPrivileges(token, 0, &privileges, 0, null_mut(), null_mut()) == 0 || GetLastError() == ERROR_NOT_ALL_ASSIGNED {
            log::warn!("this administrator may not open other users' programs");
        }
    }
}

/// Open the app's process and set its event `ready`. `None` if it can't know
/// that the helper is waiting.
fn greet_app(app: u32, ready: u64) -> Option<OwnedHandle> {
    allow_other_users_processes();
    let mut event: HANDLE = null_mut();
    // SAFETY: both handles are owned right away. A wrong `ready` makes one of
    // the calls fail.
    unsafe {
        let app = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_DUP_HANDLE, 0, app);
        if app.is_null() { return None; }
        let app = OwnedHandle::from_raw_handle(app.cast());
        if DuplicateHandle(app.as_raw_handle().cast(), ready as usize as HANDLE, GetCurrentProcess(), &mut event, EVENT_MODIFY_STATE, 0, 0) == 0 { return None; }
        let event = OwnedHandle::from_raw_handle(event.cast());
        (SetEvent(event.as_raw_handle().cast()) != 0).then_some(app)
    }
}

fn wait_for_order(file: &Path, proof: &Proof, app: &OwnedHandle) -> Option<Order> {
    let start = Instant::now();
    loop {
        // SAFETY: `app` is open.
        let app_gone = unsafe { WaitForSingleObject(app.as_raw_handle().cast(), 200) } == WAIT_OBJECT_0;
        if file.exists() {
            // Someone else's file is ignored, and the app's replaces it.
            if let Some(order) = read_order(file, proof) { return Some(order); }
        }
        if app_gone || start.elapsed() >= JOIN_LIMIT { return None; }
    }
}

fn carry_out(order: Order, program: io::Result<fs::File>) -> i32 {
    match order {
        Order::Nothing => exit::OK,
        Order::Remove => remove_service(),
        Order::Setup(setup) => match program.map_err(|_| exit::NOT_COPIED).and_then(|program| set_up(&setup, &program)) {
            Ok(()) => exit::OK,
            Err(code) => code,
        },
    }
}

fn set_up(setup: &Setup, program: &fs::File) -> Result<(), i32> {
    let folder = folder().map_err(|_| exit::NO_FOLDER)?;
    if let Some(service) = open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP).map_err(|_| exit::NOT_INSTALLED)? {
        if !stop(&service) { return Err(exit::NOT_STOPPED); }
    }
    prepare_folder(&folder).map_err(|_| exit::NO_FOLDER)?;
    // The settings go first and come back last, so stopping anywhere in
    // between leaves a service that does nothing.
    patiently(|| clear_config(&folder)).map_err(|_| exit::NOT_SAVED)?;
    copy_program(program, &folder).map_err(|_| exit::NOT_COPIED)?;
    write_state(&folder, setup, dpapi::seal, dpapi::unseal).map_err(|_| exit::NOT_SAVED)?;
    let service = register(&folder, setup).map_err(|_| exit::NOT_INSTALLED)?;
    service.start::<&str>(&[]).map_err(|_| exit::NOT_STARTED)?;
    if wait_for(&service, ServiceState::Running, STOP_LIMIT) { Ok(()) } else { Err(exit::NOT_STARTED) }
}

fn clear_config(folder: &Path) -> io::Result<()> {
    match fs::remove_file(folder.join(CONFIG_FILE)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Stop the service and leave it nothing to host with.
fn turn_off() {
    if let Ok(Some(service)) = open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP) { stop(&service); }
    if let Ok(folder) = folder() {
        if check_tree(&folder, 0).is_ok() { let _ = patiently(|| clear_config(&folder)); }
    }
}

fn remove_service() -> i32 {
    match open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE) {
        Ok(Some(service)) => {
            let stopped = stop(&service);
            // Deleted once it stops, if it hasn't.
            if service.delete().is_err() || !stopped { return exit::NOT_REMOVED; }
        }
        Ok(None) => {}
        Err(_) => return exit::NOT_REMOVED,
    }
    let Ok(folder) = folder() else { return exit::NOT_REMOVED };
    if fs::symlink_metadata(&folder).is_err() { return exit::OK; }
    // Someone else's folder has nothing of ours, and is left alone.
    if check_tree(&folder, 0).is_err() { return exit::OK; }
    let _ = undo_sas_policy(&SasValue, &folder);
    let _ = patiently(|| match fs::remove_dir_all(folder.join("bin")) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    });
    if patiently(|| clear_state(&folder)).is_err() { return exit::NOT_REMOVED; }
    // Goes only if there are no logs or recordings in it.
    let _ = fs::remove_dir(&folder);
    exit::OK
}

/// Whether the user running this set up the service that is there now.
fn owned() -> bool {
    #[derive(serde::Deserialize)]
    struct Saved { sign_in_service: Option<ServiceRecord> }
    let saved = std::env::var_os("APPDATA").and_then(|dir| fs::read(PathBuf::from(dir).join("com.opendesk.app").join(CONFIG_FILE)).ok());
    let record = saved.and_then(|bytes| serde_json::from_slice::<Saved>(&bytes).ok()).and_then(|saved| saved.sign_in_service);
    record.is_some_and(|record| installed().is_ok_and(|service| service.is_some_and(|service| record.owns(&service))))
}

/// OpenDesk is being uninstalled, so the service this user set up goes too.
/// The service runs its own copy and would otherwise stay reachable.
fn uninstall() -> i32 {
    if !owned() { return exit::OK; }
    if remove().is_ok() { exit::OK } else { exit::NOT_REMOVED }
}

// ---- the service process ----

windows_service::define_windows_service!(ffi_service_main, service_main);

/// Run as the service if Windows started this process as it.
pub fn run_windows_service() -> bool {
    if args().first().is_none_or(|arg| arg != SERVICE_ARG) { return false; }
    let _ = windows_service::service_dispatcher::start(SERVICE_NAME, ffi_service_main);
    true
}

fn service_main(_arguments: Vec<OsString>) { let _ = service_loop(); }

/// The folder the service may use, or why it must not run. A service from
/// before it had a folder of its own starts the user's copy of this program;
/// it only stops here and reads nothing.
pub(crate) fn open_service_folder() -> Result<PathBuf, String> {
    let folder = folder()?;
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    if !exe.as_os_str().eq_ignore_ascii_case(exe_in(&folder)) { return Err("this isn't the sign-in service's own copy".into()); }
    check_tree(&folder, 0)?;
    use_machine_store(MachineStore::new(folder.join(SECRETS_FILE), dpapi::seal, dpapi::unseal));
    Ok(folder)
}

/// The settings in the folder, if a host could run on them. Nobody is there
/// to approve a connection, so unattended access has to work.
pub(crate) fn load_service_config(folder: &Path) -> Result<ConfigStore, String> {
    let load = || {
        let config = ConfigStore::load_for_service(folder, crate::machine::fingerprint())?;
        let check = check_config(&config.config);
        if check.ready() { Ok(config) } else { Err(check.problem.unwrap_or_else(|| "unattended access is off".into())) }
    };
    load().inspect_err(|error: &String| note_start(folder, &format!("can't use the settings: {error}")))
}

// ---- Ctrl+Alt+Del ----

/// Asks the service to send Ctrl+Alt+Del. Only SYSTEM and administrators may
/// send it such a request.
const SEND_SAS: u32 = 200;
const POLICY_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
const POLICY_NAME: &str = "SoftwareSASGeneration";

/// The policy in the registry.
struct SasValue;

impl PolicyValue for SasValue {
    fn read(&self) -> Option<Option<u32>> {
        // The code comes as an HRESULT.
        fn missing(error: impl Into<io::Error>) -> bool { error.into().raw_os_error().is_some_and(|code| code as u32 == 0x8007_0000 | ERROR_FILE_NOT_FOUND) }
        let key = match windows_registry::LOCAL_MACHINE.open(POLICY_KEY) {
            Ok(key) => key,
            Err(error) => return if missing(error) { None } else { Some(None) },
        };
        match key.get_type(POLICY_NAME) {
            Err(error) if missing(error.clone()) => None,
            _ => Some(key.get_u32(POLICY_NAME).ok()),
        }
    }
    fn allow(&self) -> io::Result<()> {
        windows_registry::LOCAL_MACHINE.options().read().write().create().open(POLICY_KEY).and_then(|key| key.set_u32(POLICY_NAME, 1)).map_err(io::Error::other)
    }
    fn remove(&self) -> io::Result<()> {
        windows_registry::LOCAL_MACHINE.options().read().write().open(POLICY_KEY).and_then(|key| key.remove_value(POLICY_NAME)).map_err(io::Error::other)
    }
}

fn sas_policy() -> SasPolicy { SasPolicy::from_value(SasValue.read()) }

pub(crate) fn ctrl_alt_del_blocked() -> bool { sas_policy() == SasPolicy::Blocked }

/// In the service: simulate Ctrl+Alt+Del in the console session.
fn send_sas(folder: &Path) -> Result<(), SecureAttentionError> {
    let library = wide("sas.dll");
    // SAFETY: a NUL-terminated name from System32 only, and SendSAS's own
    // signature, VOID SendSAS(BOOL AsUser).
    let send = unsafe {
        let library = LoadLibraryExW(library.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if library.is_null() { return Err(SecureAttentionError::Unsupported); }
        let address = GetProcAddress(library, c"SendSAS".as_ptr().cast()).ok_or(SecureAttentionError::Unsupported)?;
        std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "system" fn(i32)>(address)
    };
    with_sas_policy(&SasValue, folder, || {
        // Not as the signed-in user: this is LocalSystem.
        unsafe { send(0) };
        // It has no result, and Winlogon looks at the policy by itself.
        std::thread::sleep(Duration::from_millis(500));
    })
}

/// In the host: Windows takes Ctrl+Alt+Del only from the service itself.
pub(crate) fn use_service_for_secure_attention() {
    fn send() -> Result<(), SecureAttentionError> {
        let failed = |reason: String| SecureAttentionError::Failed(format!("the sign-in service didn't send it: {reason}"));
        let service = open_service(ServiceAccess::USER_DEFINED_CONTROL).map_err(failed)?.ok_or_else(|| failed("it isn't installed".into()))?;
        let code = UserEventCode::from_raw(SEND_SAS).map_err(|error| failed(error.to_string()))?;
        match service.notify(code) {
            Ok(_) => Ok(()),
            Err(windows_service::Error::Winapi(error)) if error.raw_os_error() == Some(ERROR_REQUEST_REFUSED as i32) => Err(SecureAttentionError::Blocked),
            Err(windows_service::Error::Winapi(error)) => Err(failed(error.to_string())),
            Err(error) => Err(failed(error.to_string())),
        }
    }
    use_broker(Broker { policy: sas_policy, send });
}

// ---- the service's work ----

fn service_loop() -> Result<(), windows_service::Error> {
    let (stop_tx, stop_rx) = mpsc::channel();
    let sas_folder = Arc::new(OnceLock::<PathBuf>::new());
    let folder_for_sas = sas_folder.clone();
    let handler = move |control| match control {
        ServiceControl::UserEvent(code) if code.to_raw() == SEND_SAS => {
            let Some(folder) = folder_for_sas.get() else { return ServiceControlHandlerResult::NotImplemented };
            match send_sas(folder) {
                Ok(()) => ServiceControlHandlerResult::NoError,
                Err(SecureAttentionError::Blocked) => ServiceControlHandlerResult::Other(ERROR_REQUEST_REFUSED),
                Err(error) => {
                    note_start(folder, &format!("Ctrl+Alt+Del was not sent: {error}"));
                    ServiceControlHandlerResult::Other(ERROR_GEN_FAILURE)
                }
            }
        }
        ServiceControl::Stop | ServiceControl::Shutdown => { let _ = stop_tx.send(()); ServiceControlHandlerResult::NoError }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let handle = service_control_handler::register(SERVICE_NAME, handler)?;
    let report = |current_state, controls_accepted, exit_code| {
        handle.set_service_status(ServiceStatus { service_type: ServiceType::OWN_PROCESS, current_state, controls_accepted, exit_code, checkpoint: 0, wait_hint: Duration::ZERO, process_id: None })
    };
    // Without usable settings the service stops, and the app hosts instead.
    let usable = open_service_folder().and_then(|folder| {
        if let Err(error) = undo_sas_policy(&SasValue, &folder) { note_start(&folder, &format!("couldn't undo the policy for Ctrl+Alt+Del: {error}")); }
        load_service_config(&folder).map(|_| folder)
    });
    let Ok(folder) = usable else { return report(ServiceState::Stopped, ServiceControlAccept::empty(), ServiceExitCode::ServiceSpecific(1)) };
    let _ = sas_folder.set(folder.clone());
    note_start(&folder, "the service started");
    report(ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN, ServiceExitCode::Win32(0))?;
    let mut child: Option<Child> = None;
    let mut relaunch = Relaunch::default();
    let mut next_start = Some(Instant::now());
    while stop_rx.recv_timeout(Duration::from_secs(1)) == Err(mpsc::RecvTimeoutError::Timeout) {
        // SAFETY: no arguments.
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        match &child {
            Some(running) if running.exited() => {
                let lived = running.started.elapsed().as_secs();
                note_start(&folder, &format!("the host ended after {lived} s with {}", running.exit_code()));
                next_start = relaunch.after(lived).map(|wait| Instant::now() + Duration::from_secs(wait));
                child = None;
            }
            // Someone signed out, or switched to another account.
            Some(running) if running.session != session => {
                child = None;
                next_start = Some(Instant::now());
            }
            Some(_) => {}
            None if session != u32::MAX && next_start.is_some_and(|time| Instant::now() >= time) => match Child::start(session) {
                Ok(started) => child = Some(started),
                Err(error) => {
                    note_start(&folder, &format!("couldn't start the host: {error}"));
                    next_start = relaunch.after(0).map(|wait| Instant::now() + Duration::from_secs(wait));
                }
            },
            None => {}
        }
        if next_start.is_none() {
            // Running without a host would keep the app from hosting too.
            note_start(&folder, "gave up: the host keeps ending");
            return report(ServiceState::Stopped, ServiceControlAccept::empty(), ServiceExitCode::ServiceSpecific(2));
        }
    }
    // Windows must not say "stopped" while a host still runs.
    drop(child);
    report(ServiceState::Stopped, ServiceControlAccept::empty(), ServiceExitCode::Win32(0))
}

/// The host in the console session. Ends with this value.
struct Child {
    process: OwnedHandle,
    session: u32,
    started: Instant,
}

impl Child {
    fn wait(&self, milliseconds: u32) -> bool {
        // SAFETY: the handle is open.
        unsafe { WaitForSingleObject(self.process.as_raw_handle().cast(), milliseconds) == WAIT_OBJECT_0 }
    }

    fn exited(&self) -> bool { self.wait(0) }

    fn exit_code(&self) -> String {
        let mut code = 0;
        // SAFETY: the handle is open.
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle().cast(), &mut code) } == 0 { return "an unknown exit code".into(); }
        format!("exit code {code:#x}")
    }

    fn start(session: u32) -> io::Result<Self> {
        let failed = || Err(io::Error::last_os_error());
        let exe = std::env::current_exe()?;
        let mut command = wide(format!("\"{}\" {HOST_ARG} {}", exe.display(), std::process::id()));
        let mut desktop = wide(r"winsta0\default");
        let startup = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, lpDesktop: desktop.as_mut_ptr(), ..Default::default() };
        let mut process = PROCESS_INFORMATION::default();
        // SAFETY: every buffer outlives the call that uses it, and every
        // handle is owned as soon as it exists.
        unsafe {
            let mut source: HANDLE = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut source) == 0 { return failed(); }
            let source = OwnedHandle::from_raw_handle(source.cast());
            let mut token: HANDLE = null_mut();
            if DuplicateTokenEx(source.as_raw_handle().cast(), TOKEN_ALL_ACCESS, null(), SecurityImpersonation, TokenPrimary, &mut token) == 0 { return failed(); }
            let token = OwnedHandle::from_raw_handle(token.cast());
            if SetTokenInformation(token.as_raw_handle().cast(), TokenSessionId, (&raw const session).cast(), size_of::<u32>() as u32) == 0 { return failed(); }
            if CreateProcessAsUserW(token.as_raw_handle().cast(), null(), command.as_mut_ptr(), null(), null(), 0, CREATE_UNICODE_ENVIRONMENT, null(), null(), &startup, &mut process) == 0 { return failed(); }
            drop(OwnedHandle::from_raw_handle(process.hThread.cast()));
            Ok(Self { process: OwnedHandle::from_raw_handle(process.hProcess.cast()), session, started: Instant::now() })
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // SAFETY: the handle is open.
        unsafe { TerminateProcess(self.process.as_raw_handle().cast(), 0); }
        self.wait(10_000);
    }
}

/// In the host: end with the service, so it can't be left running alone.
pub(crate) fn watch_service() {
    let service = std::env::args().nth(2).and_then(|id| id.parse().ok()).and_then(|id: u32| {
        // SAFETY: the handle is owned right away.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, id) };
        (!handle.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(handle.cast()) })
    });
    std::thread::spawn(move || {
        if let Some(service) = service {
            // SAFETY: the handle is open.
            unsafe { WaitForSingleObject(service.as_raw_handle().cast(), u32::MAX); }
        }
        std::process::exit(0);
    });
}
