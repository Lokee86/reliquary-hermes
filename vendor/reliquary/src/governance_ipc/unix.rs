use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use reliquary_governance::ProfileId;
use tokio::net::{UnixListener, UnixStream};

#[derive(Clone)]
pub(super) struct Address {
    directory: PathBuf,
    socket: PathBuf,
    lock: PathBuf,
}

impl Address {
    pub(super) fn for_profile(directory: &Path, profile: ProfileId) -> io::Result<Self> {
        check_directory(directory)?;
        let id = hex::encode(profile.as_bytes());
        Ok(Self {
            directory: directory.to_owned(),
            socket: directory.join(format!("rg-{id}.sock")),
            lock: directory.join(format!("rg-{id}.lock")),
        })
    }
}

fn user() -> u32 {
    // The effective UID is the identity checked by the kernel for this socket.
    unsafe { libc::geteuid() }
}

fn private(meta: &Metadata) -> bool {
    meta.uid() == user() && meta.mode() & 0o077 == 0
}

fn check_directory(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || !private(&meta) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn socket_identity(path: &Path, check_mode: bool) -> io::Result<(u64, u64)> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_socket() || meta.uid() != user() || (check_mode && !private(&meta)) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok((meta.dev(), meta.ino()))
}

pub(super) async fn connect(address: &Address) -> io::Result<UnixStream> {
    check_directory(&address.directory)?;
    socket_identity(&address.socket, true)?;
    let stream = UnixStream::connect(&address.socket).await?;
    if stream.peer_cred()?.uid() != user() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(stream)
}

pub(super) type ServerStream = UnixStream;

pub(super) struct Listener {
    socket: UnixListener,
    path: PathBuf,
    identity: (u64, u64),
    _lock: File,
}

impl Listener {
    pub(super) fn bind(address: &Address) -> io::Result<Self> {
        check_directory(&address.directory)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&address.lock)?;
        let meta = lock.metadata()?;
        if !meta.is_file() || !private(&meta) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        lock.try_lock().map_err(io::Error::from)?;

        // The lifetime lock serializes replacement of a stale service socket after a crash.
        match socket_identity(&address.socket, false) {
            Ok(_) => fs::remove_file(&address.socket)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let socket = UnixListener::bind(&address.socket)?;
        let initialized = fs::set_permissions(&address.socket, fs::Permissions::from_mode(0o600))
            .and_then(|()| socket_identity(&address.socket, true));
        match initialized {
            Ok(identity) => Ok(Self {
                socket,
                path: address.socket.clone(),
                identity,
                _lock: lock,
            }),
            Err(error) => {
                let _ = fs::remove_file(&address.socket);
                Err(error)
            }
        }
    }

    pub(super) async fn accept(&mut self) -> io::Result<ServerStream> {
        loop {
            let (stream, _) = self.socket.accept().await?;
            if stream.peer_cred().is_ok_and(|peer| peer.uid() == user()) {
                return Ok(stream);
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if socket_identity(&self.path, false).is_ok_and(|identity| identity == self.identity) {
            let _ = fs::remove_file(&self.path);
        }
    }
}
