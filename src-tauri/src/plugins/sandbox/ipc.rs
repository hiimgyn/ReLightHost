//! Win32 objects the sandbox shares between the two processes: the audio
//! mapping, its two events and the control pipes.

use std::fs::File;
use std::io;
use std::os::windows::io::FromRawHandle;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, VirtualQuery, FILE_MAP_READ, FILE_MAP_WRITE,
    MEMORY_BASIC_INFORMATION, PAGE_READWRITE,
};
use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT};
use windows_sys::Win32::System::Threading::{CreateEventW, OpenEventW, EVENT_MODIFY_STATE, SYNCHRONIZATION_SYNCHRONIZE};

/// An owned kernel handle.
pub struct Handle(pub HANDLE);
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn owned(handle: HANDLE) -> io::Result<Handle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(Handle(handle))
    }
}

/// A freshly created object must be ours alone: a name that already exists
/// means someone else got there first.
fn created(handle: HANDLE) -> io::Result<Handle> {
    let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let handle = owned(handle)?;
    if exists {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "sandbox object name already in use"));
    }
    Ok(handle)
}

pub fn shm_name(base: &str) -> String {
    format!("Local\\{base}-shm")
}
pub fn request_event_name(base: &str) -> String {
    format!("Local\\{base}-req")
}
pub fn done_event_name(base: &str) -> String {
    format!("Local\\{base}-done")
}
/// Host → child.
pub fn request_pipe_name(base: &str) -> String {
    format!(r"\\.\pipe\{base}-h2c")
}
/// Child → host.
pub fn reply_pipe_name(base: &str) -> String {
    format!(r"\\.\pipe\{base}-c2h")
}

/// A mapped shared-memory region. Unmapped only at process exit: both
/// sides keep it for as long as anything could still touch it.
pub struct Mapping {
    _handle: Handle,
    pub ptr: *mut u8,
    pub len: usize,
}
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    pub fn create(name: &str, len: usize) -> io::Result<Self> {
        let handle = created(unsafe {
            CreateFileMappingW(INVALID_HANDLE_VALUE, ptr::null(), PAGE_READWRITE, 0, len as u32, wide(name).as_ptr())
        })?;
        Self::map(handle)
    }

    pub fn open(name: &str) -> io::Result<Self> {
        Self::map(owned(unsafe { OpenFileMappingW(FILE_MAP_READ | FILE_MAP_WRITE, 0, wide(name).as_ptr()) })?)
    }

    fn map(handle: Handle) -> io::Result<Self> {
        let view = unsafe { MapViewOfFile(handle.0, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, 0) };
        if view.Value.is_null() {
            return Err(io::Error::last_os_error());
        }
        // The view's real size (the section's, rounded up to pages).
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { VirtualQuery(view.Value, &mut info, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { _handle: handle, ptr: view.Value as *mut u8, len: info.RegionSize })
    }
}

/// Auto-reset, initially unsignalled.
pub fn create_event(name: &str) -> io::Result<Handle> {
    created(unsafe { CreateEventW(ptr::null(), 0, 0, wide(name).as_ptr()) })
}

pub fn open_event(name: &str) -> io::Result<Handle> {
    owned(unsafe { OpenEventW(EVENT_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE, 0, wide(name).as_ptr()) })
}

/// Server end of a one-way, single-client, local-only byte pipe. The
/// client (the child) opens it by name like a file; `inbound` = the server
/// reads. One-way on purpose: a synchronous duplex handle serialises its
/// I/O, so a blocked read would hold up every write.
pub fn create_pipe(name: &str, inbound: bool) -> io::Result<File> {
    let access = if inbound { PIPE_ACCESS_INBOUND } else { PIPE_ACCESS_OUTBOUND };
    let handle = unsafe {
        CreateNamedPipeW(
            wide(name).as_ptr(),
            access | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            1 << 16,
            1 << 16,
            0,
            ptr::null(),
        )
    };
    let handle = owned(handle)?;
    let file = unsafe { File::from_raw_handle(handle.0) };
    std::mem::forget(handle); // the File owns it now
    Ok(file)
}

/// 128 bits from the system RNG, as hex — the unguessable part of the
/// object names.
pub fn random_suffix() -> io::Result<String> {
    #[link(name = "advapi32")]
    extern "system" {
        /// RtlGenRandom.
        fn SystemFunction036(buffer: *mut u8, len: u32) -> u8;
    }
    let mut bytes = [0u8; 16];
    if unsafe { SystemFunction036(bytes.as_mut_ptr(), bytes.len() as u32) } == 0 {
        return Err(io::Error::other("system random number generator failed"));
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
