use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    ptr,
};

use reliquary_governance::ProfileId;
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_sys::Win32::{
    Foundation::{ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED, HANDLE, LocalFree},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        },
        GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER,
        TokenElevation, TokenSessionId, TokenUser,
    },
    System::{
        Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId},
        Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION},
    },
};

const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

#[derive(Clone)]
pub(super) struct Address(String);

impl Address {
    pub(super) fn for_profile(directory: &Path, profile: ProfileId) -> io::Result<Self> {
        if !directory.is_dir() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let path = directory
            .to_str()
            .ok_or(io::ErrorKind::InvalidInput)?
            .to_lowercase();
        let mut hash = blake3::Hasher::new();
        hash.update(&profile.as_bytes());
        hash.update(path.as_bytes());
        let digest = hash.finalize();
        let name = format!(
            r"\\.\pipe\reliquary-governance-{}",
            hex::encode(&digest.as_bytes()[..16])
        );
        Ok(Self(name))
    }
}

#[derive(PartialEq, Eq)]
struct LocalIdentity {
    sid: String,
    elevated: u32,
    session: u32,
}

impl LocalIdentity {
    fn process(pid: u32) -> io::Result<Self> {
        // Own the process and token for the lifetime of the queried SID buffer.
        unsafe {
            let process = owned_handle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid))?;
            let mut token = ptr::null_mut();
            if OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = owned_handle(token)?;
            let handle = token.as_raw_handle();
            let mut length = 0;
            GetTokenInformation(handle, TokenUser, ptr::null_mut(), 0, &mut length);
            if length < size_of::<TOKEN_USER>() as u32 {
                return Err(io::Error::last_os_error());
            }
            let mut buffer = vec![0usize; (length as usize).div_ceil(size_of::<usize>())];
            if GetTokenInformation(
                handle,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                length,
                &mut length,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
            let mut sid = ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut sid) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut units = 0;
            while *sid.add(units) != 0 {
                units += 1;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(sid, units));
            LocalFree(sid.cast());
            Ok(Self {
                sid: text,
                elevated: token_word(handle, TokenElevation)?,
                session: token_word(handle, TokenSessionId)?,
            })
        }
    }

    fn matches(&self, pipe: HANDLE, server: bool) -> io::Result<()> {
        let mut pid = 0;
        let read = unsafe {
            if server {
                GetNamedPipeServerProcessId(pipe, &mut pid)
            } else {
                GetNamedPipeClientProcessId(pipe, &mut pid)
            }
        };
        if read == 0 {
            return Err(io::Error::last_os_error());
        }
        if Self::process(pid)? != *self {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }
}

fn owned_handle(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        Err(io::Error::last_os_error())
    } else {
        // These process and token handles are non-null owned Win32 handles.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

fn token_word(token: HANDLE, field: TOKEN_INFORMATION_CLASS) -> io::Result<u32> {
    let mut value = 0u32;
    let mut length = 0;
    if unsafe {
        GetTokenInformation(
            token,
            field,
            ptr::from_mut(&mut value).cast(),
            size_of::<u32>() as u32,
            &mut length,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(value)
}

pub(super) async fn connect(address: &Address) -> io::Result<NamedPipeClient> {
    let identity = LocalIdentity::process(std::process::id())?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match ClientOptions::new()
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&address.0)
        {
            Ok(client) => {
                identity.matches(client.as_raw_handle(), true)?;
                return Ok(client);
            }
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

pub(super) type ServerStream = NamedPipeServer;

pub(super) struct Listener {
    address: Address,
    owner: LocalIdentity,
    next: NamedPipeServer,
}

impl Listener {
    pub(super) fn bind(address: &Address) -> io::Result<Self> {
        let owner = LocalIdentity::process(std::process::id())?;
        let next = pipe_instance(address, &owner.sid, true)?;
        Ok(Self {
            address: address.clone(),
            owner,
            next,
        })
    }

    pub(super) async fn accept(&mut self) -> io::Result<ServerStream> {
        loop {
            let accepted = match self.next.connect().await {
                Ok(()) => true,
                Err(error) if matches!(error.raw_os_error(), Some(code) if code == ERROR_NO_DATA as i32 || code == ERROR_PIPE_NOT_CONNECTED as i32) => {
                    false
                }
                Err(error) => return Err(error),
            };
            let next = pipe_instance(&self.address, &self.owner.sid, false)?;
            let connected = std::mem::replace(&mut self.next, next);
            if accepted && self.owner.matches(connected.as_raw_handle(), false).is_ok() {
                return Ok(connected);
            }
        }
    }
}

fn pipe_instance(address: &Address, owner: &str, first: bool) -> io::Result<NamedPipeServer> {
    // Set the owner-only DACL as part of creation so no instance is ever published with a default ACL.
    let access: Vec<u16> = format!("O:{owner}D:P(A;;GA;;;{owner})\0")
        .encode_utf16()
        .collect();
    unsafe {
        let mut descriptor = ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            access.as_ptr(),
            1,
            &mut descriptor,
            ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let pipe = ServerOptions::new()
            .reject_remote_clients(true)
            .first_pipe_instance(first)
            .create_with_security_attributes_raw(&address.0, ptr::from_mut(&mut attributes).cast());
        LocalFree(descriptor);
        pipe
    }
}
