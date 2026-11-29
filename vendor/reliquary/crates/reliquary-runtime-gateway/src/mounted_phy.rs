//! Hold the existing owner lease for a mount or for a single shared operation.
use super::*;
use reliquary_owner_session::OwnerFailureKind;
use std::{
    ops::{Deref, DerefMut},
    path::PathBuf,
    sync::MutexGuard,
    time::Duration,
};

pub(super) enum MountedPhyReader {
    Held(Arc<PhySession>),
    Shared(SharedPhy),
}

impl MountedPhyReader {
    pub(super) fn open(&self) -> Result<Arc<PhySession>, GatewayError> {
        match self {
            Self::Held(session) => Ok(Arc::clone(session)),
            Self::Shared(mount) => mount.read().map(Arc::new),
        }
    }
}

pub(super) enum MountedPhyWriter {
    Held(Mutex<PhyWriter>),
    Shared(SharedPhy),
}

pub(super) enum PhyWriteLease<'a> {
    Held(MutexGuard<'a, PhyWriter>),
    Shared(Box<PhyWriter>),
}

impl Deref for PhyWriteLease<'_> {
    type Target = PhyWriter;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Held(writer) => writer,
            Self::Shared(writer) => writer,
        }
    }
}

impl DerefMut for PhyWriteLease<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Held(writer) => writer,
            Self::Shared(writer) => writer,
        }
    }
}

impl MountedPhyWriter {
    pub(super) fn write(&self) -> Result<PhyWriteLease<'_>, GatewayError> {
        match self {
            Self::Held(writer) => writer
                .lock()
                .map(PhyWriteLease::Held)
                .map_err(|_| GatewayError::RegistryPoisoned),
            Self::Shared(mount) => mount
                .write()
                .map(|writer| PhyWriteLease::Shared(Box::new(writer))),
        }
    }
}

pub(super) struct SharedPhy {
    path: PathBuf,
    id: [u8; 16],
    history_generation: [u8; 32],
}

impl SharedPhy {
    pub(super) fn admit(path: &Path, expected: Option<[u8; 16]>) -> Result<Self, GatewayError> {
        let session = open_while_busy(|| PhySession::open_path_for_owner(path, expected))?;
        Ok(Self {
            path: path.to_path_buf(),
            id: session.owner_id(),
            history_generation: session.phy_audit_cut().history_generation,
        })
    }

    pub(super) fn id(&self) -> [u8; 16] {
        self.id
    }

    fn read(&self) -> Result<PhySession, GatewayError> {
        let session =
            open_while_busy(|| PhySession::open_path_for_owner(&self.path, Some(self.id)))?;
        self.check_generation(session.phy_audit_cut().history_generation)?;
        Ok(session)
    }

    fn write(&self) -> Result<PhyWriter, GatewayError> {
        let writer = open_while_busy(|| PhyWriter::open_path_for_owner(&self.path, Some(self.id)))?;
        self.check_generation(writer.phy_audit_cut().history_generation)?;
        Ok(writer)
    }

    fn check_generation(&self, generation: [u8; 32]) -> Result<(), GatewayError> {
        if self.history_generation != generation {
            return Err(OwnerSessionError::ManagementStale.into());
        }
        Ok(())
    }
}

fn open_while_busy<T>(
    mut open: impl FnMut() -> Result<T, OwnerSessionError>,
) -> Result<T, GatewayError> {
    for delay in [5, 10, 20, 40, 80, 100, 100] {
        match open() {
            Err(error) if error.failure_kind() == OwnerFailureKind::WriterConflict => {
                std::thread::sleep(Duration::from_millis(delay));
            }
            result => return Ok(result?),
        }
    }
    Ok(open()?)
}

pub(super) enum PhyRead<'a> {
    Session(&'a PhySession),
    Writer(&'a PhyWriter),
}

impl MountedOwner {
    pub(super) fn with_phy_read<T>(
        &self,
        owner: OwnerId,
        read: impl FnOnce(PhyRead<'_>) -> T,
    ) -> Result<T, GatewayError> {
        match self {
            Self::Phy(mount) => {
                let session = mount.open()?;
                Ok(read(PhyRead::Session(&session)))
            }
            Self::PhyWriter(mount) => match &**mount {
                MountedPhyWriter::Held(writer) => {
                    let writer = writer.lock().map_err(|_| GatewayError::RegistryPoisoned)?;
                    Ok(read(PhyRead::Writer(&writer)))
                }
                MountedPhyWriter::Shared(mount) => Ok(read(PhyRead::Session(&mount.read()?))),
            },
            _ => Err(GatewayError::WrongOwnerKind(owner)),
        }
    }
}
