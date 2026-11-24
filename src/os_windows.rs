//! Windows specifics: who is on the other end of a pipe, and handing a private
//! channel to two other processes by duplicating pipe handles into them.

use crate::Identity;
use interprocess::local_socket::{prelude::*, Stream};
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, LocalFree, DUPLICATE_SAME_ACCESS, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetTokenInformation, LookupAccountNameW, LookupAccountSidW, RevertToSelf, TokenGroups, TokenUser,
    PSID, SID_AND_ATTRIBUTES, TOKEN_GROUPS, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_JOB_MEMORY,
};
use windows_sys::Win32::System::Pipes::{CreatePipe, ImpersonateNamedPipeClient};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcess, OpenProcessToken, OpenThreadToken, PROCESS_DUP_HANDLE,
    PROCESS_SET_QUOTA, PROCESS_TERMINATE,
};

/// Direct channel handoff is implemented on this platform.
pub const DIRECT_SUPPORTED: bool = true;

const SE_GROUP_ENABLED: u32 = 0x4;
const SE_GROUP_USE_FOR_DENY_ONLY: u32 = 0x10;

struct Owned(HANDLE);
impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn sid_to_string(sid: PSID) -> io::Result<String> {
    let mut text: *mut u16 = null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut len = 0;
    unsafe {
        while *text.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text as *mut c_void);
        Ok(s)
    }
}

fn account_name(sid: PSID) -> Option<String> {
    let mut name = [0u16; 257];
    let mut domain = [0u16; 257];
    let (mut name_len, mut domain_len, mut kind) = (name.len() as u32, domain.len() as u32, 0i32);
    let ok = unsafe {
        LookupAccountSidW(null(), sid, name.as_mut_ptr(), &mut name_len, domain.as_mut_ptr(), &mut domain_len, &mut kind)
    };
    if ok == 0 {
        return None;
    }
    let name = String::from_utf16_lossy(&name[..name_len as usize]);
    let domain = String::from_utf16_lossy(&domain[..domain_len as usize]);
    Some(if domain.is_empty() { name } else { format!("{domain}\\{name}") })
}

/// Read one token information class into an aligned buffer.
fn token_info(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u64>> {
    let mut needed = 0u32;
    unsafe { GetTokenInformation(token, class, null_mut(), 0, &mut needed) };
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
    if unsafe { GetTokenInformation(token, class, buf.as_mut_ptr() as *mut c_void, needed, &mut needed) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf)
}

fn identity_from_token(token: HANDLE) -> io::Result<Identity> {
    let user = token_info(token, TokenUser)?;
    let sid = unsafe { (*(user.as_ptr() as *const TOKEN_USER)).User.Sid };
    let id = sid_to_string(sid)?;
    let name = account_name(sid).unwrap_or_else(|| id.clone());

    let groups_buf = token_info(token, TokenGroups)?;
    let groups = unsafe {
        let header = groups_buf.as_ptr() as *const TOKEN_GROUPS;
        let entries: &[SID_AND_ATTRIBUTES] =
            std::slice::from_raw_parts((*header).Groups.as_ptr(), (*header).GroupCount as usize);
        entries
            .iter()
            .filter(|g| g.Attributes & SE_GROUP_ENABLED != 0 && g.Attributes & SE_GROUP_USE_FOR_DENY_ONLY == 0)
            .filter_map(|g| sid_to_string(g.Sid).ok())
            .collect()
    };
    Ok(Identity { id, name, groups })
}

/// The user this process runs as.
pub fn own_identity() -> io::Result<Identity> {
    let mut token: HANDLE = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = Owned(token);
    identity_from_token(token.0)
}

/// The user on the other end of a pipe connection. The answer comes from the
/// kernel (by impersonating the client for a moment), never from what the client says.
pub fn peer_identity(conn: &Stream) -> io::Result<Identity> {
    let Stream::NamedPipe(named_pipe) = conn;
    let pipe = named_pipe.as_handle().as_raw_handle() as HANDLE;
    if unsafe { ImpersonateNamedPipeClient(pipe) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut token: HANDLE = null_mut();
    let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) };
    let open_error = io::Error::last_os_error();
    if unsafe { RevertToSelf() } == 0 {
        // Still wearing the client's identity: nothing this thread does next is safe.
        std::process::abort();
    }
    if opened == 0 {
        return Err(open_error);
    }
    let token = Owned(token);
    identity_from_token(token.0)
}

/// The process id on the other end of a connection.
pub fn peer_pid(conn: &Stream) -> Option<u32> {
    conn.peer_creds().ok().and_then(|c| c.pid()).map(|p| p as u32)
}

/// Executable names of a process's ancestors, nearest first, in lower case.
/// Used to tell whether a caller arrived through sshd. A parent that has exited
/// ends the chain, so a missing answer means "unknown", never "local".
pub fn ancestor_names(pid: u32) -> Vec<String> {
    let table = process_table();
    let mut names = Vec::new();
    let mut current = pid;
    for _ in 0..8 {
        let Some((parent, _)) = table.get(&current) else { break };
        let Some((_, name)) = table.get(parent) else { break };
        names.push(name.clone());
        current = *parent;
    }
    names
}

/// The process id of this process's parent, if the system will say.
pub fn parent_pid() -> Option<u32> {
    process_table().get(&std::process::id()).map(|(parent, _)| *parent).filter(|p| *p != 0)
}

/// Every running process: its id, its parent's id and its executable name in lower case.
fn process_table() -> std::collections::HashMap<u32, (u32, String)> {
    let mut table: std::collections::HashMap<u32, (u32, String)> = std::collections::HashMap::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return table;
        }
        let snapshot = Owned(snapshot);
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot.0, &mut entry);
        while more != 0 {
            let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
            table.insert(entry.th32ProcessID, (entry.th32ParentProcessID, name));
            more = Process32NextW(snapshot.0, &mut entry);
        }
    }
    table
}

/// Turn an account or group name into a SID string.
pub fn resolve_principal(name: &str) -> Option<String> {
    let wname = wide(name);
    let mut sid = [0u64; 16];
    let mut domain = [0u16; 257];
    let (mut sid_len, mut domain_len, mut kind) = ((sid.len() * 8) as u32, domain.len() as u32, 0i32);
    let ok = unsafe {
        LookupAccountNameW(
            null(),
            wname.as_ptr(),
            sid.as_mut_ptr() as PSID,
            &mut sid_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        )
    };
    if ok == 0 {
        return None;
    }
    sid_to_string(sid.as_mut_ptr() as PSID).ok()
}

/// Access control for the broker's pipe: the owner and the system, nobody else.
pub fn pipe_security(owner_sid: &str) -> io::Result<SecurityDescriptor> {
    let sddl = widestring::U16CString::from_str(format!("D:P(A;;GA;;;{owner_sid})(A;;GA;;;SY)"))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    SecurityDescriptor::deserialize(&sddl)
}

/// A process the broker may duplicate handles into.
pub struct ProcessHandle(HANDLE);
unsafe impl Send for ProcessHandle {}
unsafe impl Sync for ProcessHandle {}
impl Drop for ProcessHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

impl ProcessHandle {
    pub fn open(pid: u32) -> io::Result<Self> {
        let handle = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, pid) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(ProcessHandle(handle))
    }
}

/// Handle values, each valid only inside the process it was duplicated into.
pub struct ChannelHandles {
    pub client_in: u64,
    pub client_out: u64,
    pub worker_in: u64,
    pub worker_out: u64,
}

fn pipe() -> io::Result<(Owned, Owned)> {
    let (mut read, mut write): (HANDLE, HANDLE) = (null_mut(), null_mut());
    if unsafe { CreatePipe(&mut read, &mut write, null(), 64 * 1024) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((Owned(read), Owned(write)))
}

/// Give `target` its own copy of a handle. Our copy closes when `handle` drops.
fn give(handle: Owned, target: &ProcessHandle) -> io::Result<u64> {
    let mut theirs: HANDLE = null_mut();
    let ok = unsafe {
        DuplicateHandle(GetCurrentProcess(), handle.0, target.0, &mut theirs, 0, 0, DUPLICATE_SAME_ACCESS)
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(theirs as usize as u64)
}

/// Create a private two-way channel between a client and a worker. Afterwards
/// the broker holds neither end, so it cannot read or alter what flows over it.
pub fn create_channel(client: &ProcessHandle, worker: &ProcessHandle) -> io::Result<ChannelHandles> {
    let (to_worker_read, to_worker_write) = pipe()?;
    let (to_client_read, to_client_write) = pipe()?;
    Ok(ChannelHandles {
        worker_in: give(to_worker_read, worker)?,
        worker_out: give(to_client_write, worker)?,
        client_in: give(to_client_read, client)?,
        client_out: give(to_worker_write, client)?,
    })
}

/// Resource limits are enforced by the operating system on this platform.
pub const LIMITS_SUPPORTED: bool = true;

/// Put a worker in a job object that caps the memory and the number of processes
/// of the worker and everything it starts. The job does not end the worker when
/// the broker exits: workers are meant to outlive a broker restart.
pub fn apply_limits(pid: u32, memory_mb: Option<u64>, max_processes: Option<u32>) -> io::Result<()> {
    if memory_mb.is_none() && max_processes.is_none() {
        return Ok(());
    }
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Owned(job);
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        if let Some(mb) = memory_mb {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
            info.JobMemoryLimit = (mb as usize).saturating_mul(1024 * 1024);
        }
        if let Some(count) = max_processes {
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            info.BasicLimitInformation.ActiveProcessLimit = count;
        }
        let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
        if SetInformationJobObject(job.0, JobObjectExtendedLimitInformation, &info as *const _ as *const c_void, size) == 0 {
            return Err(io::Error::last_os_error());
        }
        let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = Owned(process);
        if AssignProcessToJobObject(job.0, process.0) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Wrap a handle value this process was given by the broker.
pub fn file_from_handle(value: u64) -> File {
    unsafe { File::from_raw_handle(value as usize as *mut c_void) }
}

// ---------------------------------------------------------------------------
// System mode: the broker as a service that starts workers under other identities.
// ---------------------------------------------------------------------------

use std::os::windows::io::OwnedHandle;
use std::path::Path;
use std::sync::atomic::{AtomicPtr, Ordering as AtomicOrdering};
use std::sync::OnceLock;
use windows_sys::Win32::Foundation::{GetLastError, SetHandleInformation, ERROR_PIPE_BUSY, GENERIC_READ, HANDLE_FLAG_INHERIT};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SetNamedSecurityInfoW, SE_FILE_OBJECT,
    SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetSecurityDescriptorDacl, LogonUserW, ACL, DACL_SECURITY_INFORMATION, LOGON32_LOGON_SERVICE,
    LOGON32_PROVIDER_DEFAULT, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, OPEN_EXISTING, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW, SERVICE_ACCEPT_SHUTDOWN,
    SERVICE_ACCEPT_STOP, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_STATUS,
    SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, INFINITE,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
};

/// The system broker is implemented on this platform.
pub const SYSTEM_SUPPORTED: bool = true;
pub const SYSTEM_SID: &str = "S-1-5-18";
pub const ADMINISTRATORS_SID: &str = "S-1-5-32-544";

/// Is this process running as LocalSystem?
pub fn is_system() -> bool {
    own_identity().map(|who| who.id == SYSTEM_SID).unwrap_or(false)
}

/// Access control for the system broker's pipe. The system and administrators
/// have full control. Everyone else who is logged on may connect and exchange
/// data, and nothing more: in particular they may not create further instances
/// of the pipe, which is how a pipe is impersonated.
pub fn pipe_security_system() -> io::Result<SecurityDescriptor> {
    // Authenticated Users covers callers and the built-in service accounts. The
    // "all services" group covers virtual accounts, in case their tokens lack it.
    let sddl = widestring::U16CString::from_str("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x12019b;;;AU)(A;;0x12019b;;;S-1-5-80-0)")
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    SecurityDescriptor::deserialize(&sddl)
}

/// Connect to the system broker's pipe as a client that can be identified but
/// not impersonated, and refuse the connection unless the pipe belongs to the
/// system or to administrators. An ordinary user who created a pipe of the same
/// name before the service started would own it, and is turned away here.
pub fn connect_system(name: &str) -> io::Result<Stream> {
    let path = wide(&format!(r"\\.\pipe\{name}"));
    let mut handle;
    let mut attempts = 0;
    loop {
        handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            break;
        }
        let busy = unsafe { GetLastError() } == ERROR_PIPE_BUSY;
        attempts += 1;
        if !busy || attempts > 5 {
            return Err(io::Error::last_os_error());
        }
        unsafe { WaitNamedPipeW(path.as_ptr(), 2000) };
    }
    let handle = Owned(handle);

    let mut owner: PSID = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    let status = unsafe {
        GetSecurityInfo(
            handle.0,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let owner_sid = sid_to_string(owner);
    unsafe { LocalFree(descriptor) };
    let owner_sid = owner_sid?;
    if owner_sid != SYSTEM_SID && owner_sid != ADMINISTRATORS_SID {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("the pipe '{name}' is owned by {owner_sid}, not by the system; refusing to talk to it"),
        ));
    }

    let raw = handle.0;
    std::mem::forget(handle);
    let owned = unsafe { OwnedHandle::from_raw_handle(raw) };
    let pipe = interprocess::os::windows::named_pipe::local_socket::Stream::try_from(owned)
        .map_err(|_| io::Error::other("the system broker's pipe could not be used as a stream"))?;
    Ok(Stream::NamedPipe(pipe))
}

/// Replace a directory's access control: the system and administrators get full
/// control, inherited by everything inside. With `public_read`, everyone may also
/// read and run what is inside (the worker script lives in such a directory).
/// Inherited entries are dropped, so nothing the parent grants leaks in.
pub fn protect_directory(path: &Path, public_read: bool) -> io::Result<()> {
    let sddl = if public_read {
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;WD)"
    } else {
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
    };
    let sddl = wide(sddl);
    let target = wide(&path.to_string_lossy());
    unsafe {
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut descriptor, null_mut()) == 0 {
            return Err(io::Error::last_os_error());
        }
        let (mut present, mut defaulted) = (0i32, 0i32);
        let mut dacl: *mut ACL = null_mut();
        let got = GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted);
        let status = if got == 0 || present == 0 {
            1
        } else {
            SetNamedSecurityInfoW(
                target.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                dacl,
                null(),
            )
        };
        LocalFree(descriptor);
        if status != 0 {
            return Err(io::Error::other(format!("could not set access control on {} (error {status})", path.display())));
        }
    }
    Ok(())
}

/// The built-in service accounts a worker may run as, as (user, domain).
/// LocalSystem is deliberately absent: it is the broker's own identity.
fn service_account(name: &str) -> Option<(&'static str, &'static str)> {
    match name.to_ascii_lowercase().replace(' ', "").as_str() {
        "localservice" | "ntauthority\\localservice" => Some(("LocalService", "NT AUTHORITY")),
        "networkservice" | "ntauthority\\networkservice" => Some(("NetworkService", "NT AUTHORITY")),
        _ => None,
    }
}

/// `virtual`: an identity of the endpoint's own, created by the broker.
fn is_virtual(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case("virtual")
}

/// Can a worker be started as this identity?
pub fn run_as_supported(name: &str) -> bool {
    service_account(name).is_some() || is_virtual(name) || named_account(name).is_some()
}

// --- Named accounts ---------------------------------------------------------
//
// A named account is an ordinary user: a local account, a domain account, or a
// group-managed service account. The broker holds no password for it. As
// LocalSystem it asks Windows for a token for that user directly ("service for
// user"), which is what Task Scheduler does for a task that runs "whether the
// user is logged on or not" without a stored password. Such a token can act as
// the user on this machine and has no credentials to present to other machines.

/// An account that exists and may be run as.
struct NamedAccount {
    user: String,
    domain: String,
    /// An account of this machine, as opposed to a domain's.
    local: bool,
}

/// Look a run-as name up. `None` when there is no such account, when the name
/// is not a user, or when it is LocalSystem by another spelling.
fn named_account(name: &str) -> Option<NamedAccount> {
    const SID_TYPE_USER: i32 = 1;
    let name = name.trim();
    let name = name.strip_prefix(".\\").unwrap_or(name);
    if name.is_empty() {
        return None;
    }
    let wname = wide(name);
    let mut sid = [0u64; 16];
    let mut domain = [0u16; 257];
    let (mut sid_len, mut domain_len, mut kind) = ((sid.len() * 8) as u32, domain.len() as u32, 0i32);
    let ok = unsafe {
        LookupAccountNameW(null(), wname.as_ptr(), sid.as_mut_ptr() as PSID, &mut sid_len, domain.as_mut_ptr(), &mut domain_len, &mut kind)
    };
    if ok == 0 || kind != SID_TYPE_USER {
        return None;
    }
    let sid_text = sid_to_string(sid.as_mut_ptr() as PSID).ok()?;
    if sid_text == SYSTEM_SID {
        return None;
    }
    // The name as Windows knows it, in case what was written is another form of it.
    let full = account_name(sid.as_mut_ptr() as PSID)?;
    let (domain, user) = full.split_once('\\')?;
    let machine = std::env::var("COMPUTERNAME").unwrap_or_default();
    Some(NamedAccount { user: user.to_string(), domain: domain.to_string(), local: domain.eq_ignore_ascii_case(&machine) })
}

#[repr(C)]
struct AnsiString {
    length: u16,
    maximum_length: u16,
    buffer: *const u8,
}

fn ansi_string(text: &'static [u8]) -> AnsiString {
    AnsiString { length: text.len() as u16, maximum_length: text.len() as u16, buffer: text.as_ptr() }
}

/// A function exported by a system library, looked up by name.
unsafe fn export(library: &str, name: &[u8]) -> io::Result<unsafe extern "system" fn() -> isize> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    let module = LoadLibraryW(wide(library).as_ptr());
    if module.is_null() {
        return Err(io::Error::last_os_error());
    }
    GetProcAddress(module, name.as_ptr()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::Unsupported, format!("{library} has no {}", String::from_utf8_lossy(&name[..name.len() - 1])))
    })
}

/// A token for a named user, obtained without a password.
fn named_token(account: &NamedAccount, note: &mut String) -> io::Result<Owned> {
    use windows_sys::Win32::Security::{DuplicateTokenEx, SecurityImpersonation, TokenPrimary};
    const LOGON_NETWORK: u32 = 3;
    const LOGON_BATCH: u32 = 4;
    const S4U_LOGON: u32 = 12; // MsV1_0S4ULogon and KerbS4ULogon share this value and layout
    const MAXIMUM_ALLOWED: u32 = 0x0200_0000;

    #[repr(C)]
    struct S4uHeader {
        message_type: u32,
        flags: u32,
        user: UnicodeString,
        domain: UnicodeString,
    }
    #[repr(C)]
    struct TokenSource {
        name: [u8; 8],
        id: [u32; 2],
    }
    type RegisterFn = unsafe extern "system" fn(*const AnsiString, *mut *mut c_void, *mut u32) -> i32;
    type LookupPackageFn = unsafe extern "system" fn(*mut c_void, *const AnsiString, *mut u32) -> i32;
    type LogonFn = unsafe extern "system" fn(
        *mut c_void,
        *const AnsiString,
        u32,
        u32,
        *const c_void,
        u32,
        *const c_void,
        *const TokenSource,
        *mut *mut c_void,
        *mut u32,
        *mut [u32; 2],
        *mut HANDLE,
        *mut [u64; 8],
        *mut i32,
    ) -> i32;
    type FreeBufferFn = unsafe extern "system" fn(*mut c_void) -> i32;
    type DeregisterFn = unsafe extern "system" fn(*mut c_void) -> i32;
    type StatusToErrorFn = unsafe extern "system" fn(i32) -> u32;

    // A local account is known to the machine's own account database; a domain
    // account to Kerberos, which wants the user as user@realm.
    let (package_name, user_field, domain_field): (&'static [u8], String, String) = if account.local {
        (b"MICROSOFT_AUTHENTICATION_PACKAGE_V1_0", account.user.clone(), account.domain.clone())
    } else {
        (b"Kerberos", format!("{}@{}", account.user, account.domain), String::new())
    };

    unsafe {
        let register: RegisterFn = std::mem::transmute(export("secur32.dll", b"LsaRegisterLogonProcess\0")?);
        let lookup: LookupPackageFn = std::mem::transmute(export("secur32.dll", b"LsaLookupAuthenticationPackage\0")?);
        let logon: LogonFn = std::mem::transmute(export("secur32.dll", b"LsaLogonUser\0")?);
        let free_buffer: FreeBufferFn = std::mem::transmute(export("secur32.dll", b"LsaFreeReturnBuffer\0")?);
        let deregister: DeregisterFn = std::mem::transmute(export("secur32.dll", b"LsaDeregisterLogonProcess\0")?);
        let to_error: StatusToErrorFn = std::mem::transmute(export("advapi32.dll", b"LsaNtStatusToWinError\0")?);
        let describe = |status: i32| io::Error::from_raw_os_error(to_error(status) as i32).to_string();

        let mut lsa: *mut c_void = null_mut();
        let mut mode = 0u32;
        let status = register(&ansi_string(b"psagentd"), &mut lsa, &mut mode);
        if status != 0 {
            return Err(io::Error::other(format!("could not register with the security authority: {}", describe(status))));
        }
        let mut package = 0u32;
        let status = lookup(lsa, &ansi_string(package_name), &mut package);
        if status != 0 {
            deregister(lsa);
            return Err(io::Error::other(format!("could not find the logon package: {}", describe(status))));
        }

        // The request is one block: a header followed by the two strings it points into.
        let user_w: Vec<u16> = user_field.encode_utf16().collect();
        let domain_w: Vec<u16> = domain_field.encode_utf16().collect();
        let header_size = std::mem::size_of::<S4uHeader>();
        let total = header_size + (user_w.len() + domain_w.len()) * 2;
        let mut block = vec![0u64; total.div_ceil(8) + 1];
        let base = block.as_mut_ptr() as *mut u8;
        let user_at = base.add(header_size) as *mut u16;
        let domain_at = user_at.add(user_w.len());
        std::ptr::copy_nonoverlapping(user_w.as_ptr(), user_at, user_w.len());
        std::ptr::copy_nonoverlapping(domain_w.as_ptr(), domain_at, domain_w.len());
        let header = base as *mut S4uHeader;
        (*header).message_type = S4U_LOGON;
        (*header).flags = 0;
        (*header).user = UnicodeString { length: (user_w.len() * 2) as u16, maximum_length: (user_w.len() * 2) as u16, buffer: user_at };
        (*header).domain =
            UnicodeString { length: (domain_w.len() * 2) as u16, maximum_length: (domain_w.len() * 2) as u16, buffer: domain_at };

        let source = TokenSource { name: *b"psagent\0", id: [0, 0] };
        let attempt = |logon_type: u32| -> Result<Owned, String> {
            let mut profile: *mut c_void = null_mut();
            let (mut profile_len, mut logon_id, mut quotas, mut sub_status) = (0u32, [0u32; 2], [0u64; 8], 0i32);
            let mut token: HANDLE = null_mut();
            let status = logon(
                lsa,
                &ansi_string(b"psagentd"),
                logon_type,
                package,
                base as *const c_void,
                total as u32,
                null(),
                &source,
                &mut profile,
                &mut profile_len,
                &mut logon_id,
                &mut token,
                &mut quotas,
                &mut sub_status,
            );
            if !profile.is_null() {
                free_buffer(profile);
            }
            if status != 0 {
                let detail = if sub_status != 0 && sub_status != status { format!(" ({})", describe(sub_status)) } else { String::new() };
                return Err(format!("{}{detail}", describe(status)));
            }
            // Whatever kind of token came back, a process needs a primary one.
            let token = Owned(token);
            let mut primary: HANDLE = null_mut();
            if DuplicateTokenEx(token.0, MAXIMUM_ALLOWED, null(), SecurityImpersonation, TokenPrimary, &mut primary) == 0 {
                return Err(io::Error::last_os_error().to_string());
            }
            Ok(Owned(primary))
        };

        // Network first: every ordinary user may log on that way, so nothing has to
        // be granted. Batch is the fallback, for machines whose policy denies
        // network logon to local accounts; it needs the "log on as a batch job" right.
        let mut failures: Vec<String> = Vec::new();
        let mut outcome = None;
        for (name, logon_type) in [("network logon", LOGON_NETWORK), ("batch logon", LOGON_BATCH)] {
            match attempt(logon_type) {
                Ok(token) => {
                    *note = if failures.is_empty() {
                        format!("named account {}\\{} logged on without a password ({name})", account.domain, account.user)
                    } else {
                        format!(
                            "named account {}\\{} logged on without a password ({name}) after: {}",
                            account.domain,
                            account.user,
                            failures.join("; ")
                        )
                    };
                    outcome = Some(token);
                    break;
                }
                Err(e) => failures.push(format!("{name}: {e}")),
            }
        }
        deregister(lsa);
        outcome.ok_or_else(|| {
            io::Error::other(format!("could not log on {}\\{}: {}", account.domain, account.user, failures.join("; ")))
        })
    }
}

// --- Virtual accounts -------------------------------------------------------
//
// A virtual account is a name and a SID registered with the local security
// authority, with no password and no entry in any account database. Windows uses
// them for services (NT SERVICE\name) and WinRM uses them for JEA. Registering
// one and logging it on both need the "act as part of the operating system"
// privilege, which LocalSystem holds.
//
// Each endpoint gets its own account, <domain>\<endpoint>, so rights can be
// granted to one endpoint and to nothing else. The registrations live in the
// security authority's memory: the broker adds them when it first needs them
// and removes them when it stops.

const LOGON32_PROVIDER_VIRTUAL: u32 = 4;
const MAPPING_ADD: i32 = 0;
const MAPPING_REMOVE: i32 = 1;
const MAPPING_NAME_COLLISION: i32 = 2;
const MAPPING_SID_COLLISION: i32 = 3;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
struct MappingAdd {
    domain: UnicodeString,
    account: UnicodeString,
    sid: PSID,
    flags: u32,
}

#[repr(C)]
struct MappingRemove {
    domain: UnicodeString,
    account: UnicodeString,
}

#[repr(C)]
struct MappingOutput {
    error: i32,
}

type ManageMappingFn = unsafe extern "system" fn(i32, *const c_void, *mut *mut MappingOutput) -> i32;
type FreeMemoryFn = unsafe extern "system" fn(*mut c_void) -> i32;
type LogonExFn = unsafe extern "system" fn(
    *const u16,
    *const u16,
    *const u16,
    u32,
    u32,
    *const TOKEN_GROUPS,
    *mut HANDLE,
    *mut PSID,
    *mut *mut c_void,
    *mut u32,
    *mut c_void,
) -> i32;

/// The accounts this process registered, to remove when it stops: (domain, account).
static VIRTUAL_ADDED: std::sync::Mutex<Vec<(String, Option<String>)>> = std::sync::Mutex::new(Vec::new());

/// The domain name virtual accounts appear under, and the number that makes
/// their SIDs: S-1-5-<number>-... Windows reserves 80 to 111 for this purpose.
fn virtual_settings() -> (String, u32) {
    let domain = std::env::var("PSAGENT_VIRTUAL_DOMAIN").unwrap_or_else(|_| "PSAgent".to_string());
    let rid = std::env::var("PSAGENT_VIRTUAL_RID").ok().and_then(|v| v.parse().ok()).unwrap_or(103);
    (domain, rid)
}

fn fnv1a(text: &str, seed: u64) -> u64 {
    text.bytes().fold(seed, |hash, byte| (hash ^ byte as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

/// The SID of an endpoint's virtual account. Derived from the endpoint's name,
/// so it is the same on every start and rights granted to it keep working.
pub fn virtual_account_sid(endpoint: &str) -> String {
    let (_, rid) = virtual_settings();
    let name = endpoint.to_ascii_lowercase();
    let (a, b) = (fnv1a(&name, 0xcbf2_9ce4_8422_2325), fnv1a(&name, 0x8422_2325_cbf2_9ce4));
    format!("S-1-5-{rid}-{}-{}-{}-{}", a as u32, (a >> 32) as u32, b as u32, (b >> 32) as u32)
}

/// The name of an endpoint's virtual account, as `domain\endpoint`.
pub fn virtual_account_name(endpoint: &str) -> String {
    format!("{}\\{endpoint}", virtual_settings().0)
}

struct LocalSid(PSID);
impl Drop for LocalSid {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

fn sid_from_string(text: &str) -> io::Result<LocalSid> {
    let mut sid: PSID = null_mut();
    if unsafe { windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW(wide(text).as_ptr(), &mut sid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(LocalSid(sid))
}

/// A function of advapi32 that has no declaration in the public headers.
unsafe fn advapi32(name: &[u8]) -> io::Result<unsafe extern "system" fn() -> isize> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    let module = LoadLibraryW(wide("advapi32.dll").as_ptr());
    if module.is_null() {
        return Err(io::Error::last_os_error());
    }
    GetProcAddress(module, name.as_ptr()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::Unsupported, format!("advapi32 has no {}", String::from_utf8_lossy(&name[..name.len() - 1])))
    })
}

fn unicode_string(buffer: &mut Vec<u16>) -> UnicodeString {
    // `buffer` ends with a terminator, which the counted length leaves out.
    let bytes = ((buffer.len().saturating_sub(1)) * 2) as u16;
    UnicodeString { length: bytes, maximum_length: bytes + 2, buffer: buffer.as_mut_ptr() }
}

const EMPTY_UNICODE: UnicodeString = UnicodeString { length: 0, maximum_length: 0, buffer: null_mut() };

/// Register a domain (when `account` is `None`) or an account in it. A name or
/// SID that is already registered counts as success: it is ours from an earlier run.
fn add_mapping(domain: &str, account: Option<&str>, sid: &str) -> io::Result<()> {
    let sid = sid_from_string(sid)?;
    let mut domain_w = wide(domain);
    let mut account_w = account.map(wide);
    let input = MappingAdd {
        domain: unicode_string(&mut domain_w),
        account: account_w.as_mut().map(unicode_string).unwrap_or(EMPTY_UNICODE),
        sid: sid.0,
        flags: 0,
    };
    unsafe {
        let manage: ManageMappingFn = std::mem::transmute(advapi32(b"LsaManageSidNameMapping\0")?);
        let free: FreeMemoryFn = std::mem::transmute(advapi32(b"LsaFreeMemory\0")?);
        let mut output: *mut MappingOutput = null_mut();
        let status = manage(MAPPING_ADD, &input as *const _ as *const c_void, &mut output);
        let error = if output.is_null() { 0 } else { (*output).error };
        if !output.is_null() {
            free(output as *mut c_void);
        }
        let added = status == 0 && error == 0;
        if added || error == MAPPING_NAME_COLLISION || error == MAPPING_SID_COLLISION {
            // Already there is fine if it is ours: left by an earlier broker that
            // could not remove it. Make sure the name really means our SID, then
            // take responsibility for removing it.
            let full_name = match account {
                Some(account) => format!("{domain}\\{account}"),
                None => domain.to_string(),
            };
            let expected = sid_to_string(sid.0)?;
            return match resolve_principal(&full_name) {
                Some(actual) if actual.eq_ignore_ascii_case(&expected) => {
                    let entry = (domain.to_string(), account.map(str::to_string));
                    let mut ours = VIRTUAL_ADDED.lock().unwrap();
                    if !ours.contains(&entry) {
                        ours.push(entry);
                    }
                    Ok(())
                }
                other => Err(io::Error::other(format!(
                    "the name '{full_name}' is registered to {} and not to {expected}; choose another virtual-account domain or number",
                    other.unwrap_or_else(|| "nothing that can be looked up".to_string())
                ))),
            };
        }
        Err(io::Error::other(format!(
            "could not register '{}{}' with the security authority (status 0x{:08x}, mapping error {error})",
            domain,
            account.map(|a| format!("\\{a}")).unwrap_or_default(),
            status as u32
        )))
    }
}

/// Remove one registration. `Ok` also when it was not there.
fn remove_mapping(domain: &str, account: Option<&str>) -> Result<(), String> {
    const MAPPING_NOT_FOUND: i32 = 7;
    let mut domain_w = wide(domain);
    let mut account_w = account.map(wide);
    let input = MappingRemove {
        domain: unicode_string(&mut domain_w),
        account: account_w.as_mut().map(unicode_string).unwrap_or(EMPTY_UNICODE),
    };
    unsafe {
        let manage: ManageMappingFn = std::mem::transmute(advapi32(b"LsaManageSidNameMapping\0").map_err(|e| e.to_string())?);
        let free: FreeMemoryFn = std::mem::transmute(advapi32(b"LsaFreeMemory\0").map_err(|e| e.to_string())?);
        let mut output: *mut MappingOutput = null_mut();
        let status = manage(MAPPING_REMOVE, &input as *const _ as *const c_void, &mut output);
        let error = if output.is_null() { 0 } else { (*output).error };
        if !output.is_null() {
            free(output as *mut c_void);
        }
        if (status == 0 && error == 0) || error == MAPPING_NOT_FOUND {
            Ok(())
        } else {
            Err(format!("status 0x{:08x}, mapping error {error}", status as u32))
        }
    }
}

/// Remove every virtual account this process registered, then their domain.
/// An account stays registered while anything still runs as it, so this is
/// called after the workers have gone, and retries for a short while. Returns
/// what could not be removed; those names stay until the next restart of Windows.
pub fn remove_virtual_accounts() -> Vec<String> {
    for sid_text in std::mem::take(&mut *RIGHTS_GRANTED.lock().unwrap()) {
        if let Ok(sid) = sid_from_string(&sid_text) {
            let _ = set_service_logon_right(sid.0, false);
        }
    }
    let mut pending = std::mem::take(&mut *VIRTUAL_ADDED.lock().unwrap());
    // Accounts before the domain they are in.
    pending.sort_by_key(|(_, account)| account.is_none());
    let mut problems: Vec<String> = Vec::new();
    for round in 0..12 {
        problems.clear();
        let mut still: Vec<(String, Option<String>)> = Vec::new();
        for (domain, account) in pending {
            if let Err(e) = remove_mapping(&domain, account.as_deref()) {
                problems.push(format!("{domain}{}: {e}", account.as_deref().map(|a| format!("\\{a}")).unwrap_or_default()));
                still.push((domain, account));
            }
        }
        pending = still;
        if pending.is_empty() {
            break;
        }
        if round < 11 {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    problems
}
/// Grant or withdraw the right to log on as a service for one SID, in the local
/// security policy. Unlike the name registration this is stored on disk, so
/// every grant is withdrawn again when the broker stops.
fn set_service_logon_right(sid: PSID, grant: bool) -> io::Result<()> {
    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root: HANDLE,
        name: *mut UnicodeString,
        attributes: u32,
        descriptor: *mut c_void,
        quality: *mut c_void,
    }
    type OpenPolicyFn = unsafe extern "system" fn(*const UnicodeString, *const ObjectAttributes, u32, *mut *mut c_void) -> i32;
    type AddRightsFn = unsafe extern "system" fn(*mut c_void, PSID, *const UnicodeString, u32) -> i32;
    type RemoveRightsFn = unsafe extern "system" fn(*mut c_void, PSID, u8, *const UnicodeString, u32) -> i32;
    type CloseFn = unsafe extern "system" fn(*mut c_void) -> i32;
    const POLICY_CREATE_ACCOUNT: u32 = 0x10;
    const POLICY_LOOKUP_NAMES: u32 = 0x800;
    unsafe {
        let open: OpenPolicyFn = std::mem::transmute(advapi32(b"LsaOpenPolicy\0")?);
        let close: CloseFn = std::mem::transmute(advapi32(b"LsaClose\0")?);
        let attributes = ObjectAttributes {
            length: std::mem::size_of::<ObjectAttributes>() as u32,
            root: null_mut(),
            name: null_mut(),
            attributes: 0,
            descriptor: null_mut(),
            quality: null_mut(),
        };
        let mut policy: *mut c_void = null_mut();
        let status = open(null(), &attributes, POLICY_CREATE_ACCOUNT | POLICY_LOOKUP_NAMES, &mut policy);
        if status != 0 {
            return Err(io::Error::other(format!("could not open the security policy (status 0x{:08x})", status as u32)));
        }
        let mut right_w = wide("SeServiceLogonRight");
        let right = unicode_string(&mut right_w);
        let status = if grant {
            let add: AddRightsFn = std::mem::transmute(advapi32(b"LsaAddAccountRights\0")?);
            add(policy, sid, &right, 1)
        } else {
            let remove: RemoveRightsFn = std::mem::transmute(advapi32(b"LsaRemoveAccountRights\0")?);
            remove(policy, sid, 0, &right, 1)
        };
        close(policy);
        if status != 0 {
            return Err(io::Error::other(format!("could not change the logon right (status 0x{:08x})", status as u32)));
        }
    }
    Ok(())
}

/// SIDs this process granted the service logon right to, to withdraw on stop.
static RIGHTS_GRANTED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Log on the endpoint's virtual account, registering it first if need be.
///
/// Which preconditions Windows wants for this is thinly documented, so the
/// logon is tried in a fixed order of variants, least intrusive first, and the
/// one that works is reported in `note` along with what the others said.
fn virtual_token(endpoint: &str, note: &mut String) -> io::Result<Owned> {
    use windows_sys::Win32::Security::{DuplicateTokenEx, SecurityImpersonation, TokenPrimary};
    const LOGON_INTERACTIVE: u32 = 2;
    const LOGON_NETWORK: u32 = 3;
    const LOGON_BATCH: u32 = 4;
    const MAXIMUM_ALLOWED: u32 = 0x0200_0000;

    let (domain, rid) = virtual_settings();
    add_mapping(&domain, None, &format!("S-1-5-{rid}"))?;
    let account_sid_text = virtual_account_sid(endpoint);
    add_mapping(&domain, Some(endpoint), &account_sid_text)?;

    // "All services" is the group through which Windows gives its own services'
    // virtual accounts the right to log on as a service.
    let all_services = sid_from_string("S-1-5-80-0")?;
    let groups = TOKEN_GROUPS { GroupCount: 1, Groups: [SID_AND_ATTRIBUTES { Sid: all_services.0, Attributes: 7 }] };
    let (user_w, domain_w, empty_w) = (wide(endpoint), wide(&domain), wide(""));
    let logon: LogonExFn = unsafe { std::mem::transmute(advapi32(b"LogonUserExExW\0")?) };

    let attempt = |logon_type: u32, with_group: bool, empty_password: bool| -> io::Result<Owned> {
        let mut token: HANDLE = null_mut();
        let ok = unsafe {
            logon(
                user_w.as_ptr(),
                domain_w.as_ptr(),
                if empty_password { empty_w.as_ptr() } else { null() },
                logon_type,
                LOGON32_PROVIDER_VIRTUAL,
                if with_group { &groups } else { null() },
                &mut token,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Owned(token);
        if logon_type != LOGON_NETWORK {
            return Ok(token);
        }
        // A network logon yields a token for impersonation; a process needs a primary one.
        let mut primary: HANDLE = null_mut();
        if unsafe { DuplicateTokenEx(token.0, MAXIMUM_ALLOWED, null(), SecurityImpersonation, TokenPrimary, &mut primary) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Owned(primary))
    };

    // Measured on Windows 11 (build 26200), as LocalSystem:
    //   interactive logon                    works
    //   service or batch logon               refused: the account lacks that logon right
    //   service logon + all-services group   access denied: that group cannot be added this way
    //   network logon                        invalid parameter
    // So interactive goes first. Every refused attempt writes a logon-failure
    // event to the Security log, which is the reason not to try the others first.
    let _ = (LOGON_NETWORK, LOGON_BATCH);
    let mut failures: Vec<String> = Vec::new();
    let variants: [(&str, u32, bool, bool); 2] = [
        ("interactive logon", LOGON_INTERACTIVE, false, false),
        ("service logon", LOGON32_LOGON_SERVICE, false, false),
    ];
    for (name, logon_type, with_group, empty_password) in variants {
        match attempt(logon_type, with_group, empty_password) {
            Ok(token) => {
                *note = if failures.is_empty() {
                    format!("virtual account {domain}\\{endpoint} logged on ({name})")
                } else {
                    format!("virtual account {domain}\\{endpoint} logged on ({name}) after: {}", failures.join("; "))
                };
                return Ok(token);
            }
            Err(e) => failures.push(format!("{name}: {e}")),
        }
    }

    // Last resort: write the logon right into the security policy for this one SID.
    let account_sid = sid_from_string(&account_sid_text)?;
    match set_service_logon_right(account_sid.0, true) {
        Ok(()) => {
            RIGHTS_GRANTED.lock().unwrap().push(account_sid_text.clone());
            match attempt(LOGON32_LOGON_SERVICE, false, false).or_else(|_| attempt(LOGON32_LOGON_SERVICE, true, true)) {
                Ok(token) => {
                    *note = format!(
                        "virtual account {domain}\\{endpoint}: service logon worked after granting the logon right; before it: [{}]",
                        failures.join("; ")
                    );
                    return Ok(token);
                }
                Err(e) => failures.push(format!("service logon after granting the right: {e}")),
            }
        }
        Err(e) => failures.push(format!("granting the logon right: {e}")),
    }
    Err(io::Error::other(format!("could not log on the virtual account {domain}\\{endpoint}: {}", failures.join("; "))))
}
/// A primary token for the identity an endpoint runs as.
fn logon_token(account: &str, endpoint: &str, note: &mut String) -> io::Result<Owned> {
    if let Some((user, domain)) = service_account(account) {
        let mut token: HANDLE = null_mut();
        let ok = unsafe {
            LogonUserW(wide(user).as_ptr(), wide(domain).as_ptr(), null(), LOGON32_LOGON_SERVICE, LOGON32_PROVIDER_DEFAULT, &mut token)
        };
        if ok == 0 {
            return Err(io::Error::other(format!("could not log on as {user}: {}", io::Error::last_os_error())));
        }
        return Ok(Owned(token));
    }
    if is_virtual(account) {
        return virtual_token(endpoint, note);
    }
    if let Some(named) = named_account(account) {
        return named_token(&named, note);
    }
    Err(io::Error::new(io::ErrorKind::Unsupported, format!("cannot run as '{account}': there is no such user account")))
}

fn quote_argument(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    format!("\"{}\"", arg.replace('"', "\\\""))
}

/// A started process, kept so its exit can be waited for.
pub struct StartedProcess {
    pub pid: u32,
    handle: Owned,
}
unsafe impl Send for StartedProcess {}

impl StartedProcess {
    pub fn kill(&self) {
        unsafe { windows_sys::Win32::System::Threading::TerminateProcess(self.handle.0, 1) };
    }

    pub fn wait(self) {
        unsafe { WaitForSingleObject(self.handle.0, INFINITE) };
    }
}

/// Start a program as a built-in service account, or as the endpoint's own
/// virtual account. Only a process running as LocalSystem can do this. The program gets that account's own environment
/// plus `extra_env`, no window, no input, and `log` as its output.
pub fn launch_as(
    account: &str,
    endpoint: &str,
    program: &str,
    args: &[String],
    extra_env: &[(String, String)],
    log: &Path,
) -> io::Result<StartedProcess> {
    let mut note = String::new();
    let token = logon_token(account, endpoint, &mut note)?;
    if !note.is_empty() {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
            use std::io::Write;
            let _ = writeln!(f, "psagentd: {note}");
        }
    }
    let user = if is_virtual(account) { virtual_account_name(endpoint) } else { account.to_string() };
    unsafe {

        // The account's own environment, with ours added.
        let mut block: *mut c_void = null_mut();
        if CreateEnvironmentBlock(&mut block, token.0, 0) == 0 {
            return Err(io::Error::other(format!("could not build an environment for {user}: {}", io::Error::last_os_error())));
        }
        let mut variables: Vec<(String, String)> = Vec::new();
        let mut cursor = block as *const u16;
        loop {
            let mut len = 0;
            while *cursor.add(len) != 0 {
                len += 1;
            }
            if len == 0 {
                break;
            }
            let entry = String::from_utf16_lossy(std::slice::from_raw_parts(cursor, len));
            if let Some((key, value)) = entry.split_once('=').filter(|(k, _)| !k.is_empty()) {
                variables.push((key.to_string(), value.to_string()));
            }
            cursor = cursor.add(len + 1);
        }
        DestroyEnvironmentBlock(block);
        for (key, value) in extra_env {
            variables.retain(|(k, _)| !k.eq_ignore_ascii_case(key));
            variables.push((key.clone(), value.clone()));
        }
        let mut environment: Vec<u16> = Vec::new();
        for (key, value) in &variables {
            environment.extend(format!("{key}={value}").encode_utf16());
            environment.push(0);
        }
        environment.push(0);

        // Output goes to the log; input is nothing. These two handles are the
        // only ones the new process is meant to inherit.
        let log_file = std::fs::OpenOptions::new().create(true).append(true).open(log)?;
        let nul_file = std::fs::OpenOptions::new().read(true).write(true).open("NUL")?;
        let log_handle = log_file.as_raw_handle() as HANDLE;
        let nul_handle = nul_file.as_raw_handle() as HANDLE;
        SetHandleInformation(log_handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
        SetHandleInformation(nul_handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);

        let mut command: Vec<u16> = wide(
            &std::iter::once(program.to_string())
                .chain(args.iter().cloned())
                .map(|a| quote_argument(&a))
                .collect::<Vec<_>>()
                .join(" "),
        );
        // An empty desktop name makes Windows give the process the window station
        // of its own logon session instead of the service's, which it may not enter.
        let mut desktop = wide("");
        let mut startup: STARTUPINFOW = std::mem::zeroed();
        startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        startup.lpDesktop = desktop.as_mut_ptr();
        startup.dwFlags = STARTF_USESTDHANDLES;
        startup.hStdInput = nul_handle;
        startup.hStdOutput = log_handle;
        startup.hStdError = log_handle;
        let mut info: PROCESS_INFORMATION = std::mem::zeroed();
        let directory = wide(&std::env::var("SystemRoot").map(|r| format!(r"{r}\System32")).unwrap_or_else(|_| r"C:\Windows\System32".into()));
        let started = CreateProcessAsUserW(
            token.0,
            null(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            environment.as_ptr() as *const c_void,
            directory.as_ptr(),
            &startup,
            &mut info,
        );
        if started == 0 {
            return Err(io::Error::other(format!("could not start the worker as {user}: {}", io::Error::last_os_error())));
        }
        CloseHandle(info.hThread);
        Ok(StartedProcess { pid: info.dwProcessId, handle: Owned(info.hProcess) })
    }
}

// --- Running as a Windows service ---

type ServiceBody = Box<dyn Fn() + Send + Sync>;
static SERVICE_NAME: OnceLock<Vec<u16>> = OnceLock::new();
static SERVICE_BODY: OnceLock<ServiceBody> = OnceLock::new();
static SERVICE_ON_STOP: OnceLock<ServiceBody> = OnceLock::new();
static SERVICE_STATUS_HANDLE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

fn report_service_state(state: u32) {
    let handle = SERVICE_STATUS_HANDLE.load(AtomicOrdering::SeqCst);
    if handle.is_null() {
        return;
    }
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 },
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 5000,
    };
    unsafe { SetServiceStatus(handle, &status) };
}

/// Tell the service manager this service has stopped. Call before exiting on a
/// stop that did not come from the service manager.
pub fn service_stopped() {
    report_service_state(SERVICE_STOPPED);
}

unsafe extern "system" fn service_control(control: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    if control == SERVICE_CONTROL_STOP || control == SERVICE_CONTROL_SHUTDOWN {
        report_service_state(SERVICE_STOP_PENDING);
        if let Some(on_stop) = SERVICE_ON_STOP.get() {
            on_stop();
        }
        report_service_state(SERVICE_STOPPED);
    }
    0
}

unsafe extern "system" fn service_main(_: u32, _: *mut *mut u16) {
    let Some(name) = SERVICE_NAME.get() else { return };
    let handle = RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(service_control), null_mut());
    if handle.is_null() {
        return;
    }
    SERVICE_STATUS_HANDLE.store(handle, AtomicOrdering::SeqCst);
    report_service_state(SERVICE_RUNNING);
    if let Some(body) = SERVICE_BODY.get() {
        body();
    }
}

/// Run `body` as the Windows service `name`. Returns when the service has
/// stopped, or at once with an error if this process was not started by the
/// service manager. `on_stop` runs when the service manager asks for a stop.
pub fn run_service(name: &str, body: impl Fn() + Send + Sync + 'static, on_stop: impl Fn() + Send + Sync + 'static) -> io::Result<()> {
    let _ = SERVICE_NAME.set(wide(name));
    let _ = SERVICE_BODY.set(Box::new(body));
    let _ = SERVICE_ON_STOP.set(Box::new(on_stop));
    let name = SERVICE_NAME.get().expect("service name was just set");
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_ptr() as *mut u16, lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW { lpServiceName: null_mut(), lpServiceProc: None },
    ];
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
