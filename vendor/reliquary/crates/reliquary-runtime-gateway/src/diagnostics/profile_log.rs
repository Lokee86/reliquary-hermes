use super::{OperationReference, TARGET};
use serde_json::{Map, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
};
use tracing_appender::non_blocking::{NonBlocking, NonBlockingBuilder, WorkerGuard};
use tracing_subscriber::{Layer, layer::Context, prelude::*};

const FILE_LIMIT: u64 = 4 * 1024 * 1024;
const FILE_NAME: &str = "diagnostics.jsonl";
const PREVIOUS_NAME: &str = "diagnostics.previous.jsonl";

/// Keep this guard alive for the lifetime of the dedicated profile process.
pub struct ProfileLogGuard {
    _worker: WorkerGuard,
}

/// Install a content-free sink in a dedicated native service process.
/// The caller owns the exclusive lease for this profile directory.
pub fn install_profile_log(directory: &Path) -> io::Result<ProfileLogGuard> {
    let (dispatch, guard) = profile_dispatch(directory)?;
    tracing::dispatcher::set_global_default(dispatch).map_err(io::Error::other)?;
    Ok(guard)
}

fn profile_dispatch(directory: &Path) -> io::Result<(tracing::Dispatch, ProfileLogGuard)> {
    let log = RollingLog::open(directory, FILE_LIMIT)?;
    let (writer, worker) = NonBlockingBuilder::default()
        .buffered_lines_limit(256)
        .thread_name("reliquary-diagnostics")
        .finish(log);
    let layer = JsonLog(writer).with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
        metadata.target() == TARGET
    }));
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(layer));
    Ok((dispatch, ProfileLogGuard { _worker: worker }))
}

#[cfg(test)]
pub(crate) fn capture_profile_log<T>(directory: &Path, run: impl FnOnce() -> T) -> T {
    let (dispatch, _guard) = profile_dispatch(directory).unwrap();
    tracing::dispatcher::with_default(&dispatch, run)
}

struct JsonLog(NonBlocking);

impl<S: Subscriber> Layer<S> for JsonLog {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        if event.metadata().target() != TARGET {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        if !["operation", "phase", "outcome"]
            .iter()
            .all(|key| fields.0.contains_key(*key))
        {
            return;
        }
        fields
            .0
            .entry("operation_ref")
            .or_insert_with(|| Value::String(OperationReference::current_or_new().to_string()));
        fields.0.insert("schema_version".into(), Value::from(1));
        fields.0.insert(
            "level".into(),
            Value::from(event.metadata().level().as_str()),
        );
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        fields.0.insert(
            "timestamp_ms".into(),
            Value::from(super::milliseconds(timestamp)),
        );
        if let Ok(mut record) = serde_json::to_vec(&fields.0) {
            record.push(b'\n');
            let _ = self.0.clone().write_all(&record);
        }
    }
}

#[derive(Default)]
struct Fields(Map<String, Value>);

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        let name = field.name();
        let accepted = match name {
            "operation" | "phase" | "outcome" | "code" | "action" | "owner_kind" | "open_mode"
            | "checkpoint" | "route" => {
                !value.is_empty()
                    && value.len() <= 64
                    && value.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                    })
            }
            "operation_ref" => {
                value.len() == 32
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
            }
            _ => false,
        };
        if accepted {
            self.0.insert(name.to_owned(), Value::from(value));
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if matches!(
            field.name(),
            "elapsed_ms" | "retry_after_ms" | "scheduled_delay_ms" | "provider_status"
        ) {
            self.0.insert(field.name().to_owned(), Value::from(value));
        }
    }

    fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}
}

struct RollingLog {
    directory: PathBuf,
    file: Option<File>,
    length: u64,
    limit: u64,
}

impl RollingLog {
    fn open(directory: &Path, limit: u64) -> io::Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match directory.symlink_metadata() {
            Ok(metadata) => {
                if !metadata.is_dir() || redirects(&metadata) {
                    return Err(io::Error::other("invalid profile diagnostics directory"));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => builder.create(directory)?,
            Err(error) => return Err(error),
        }
        let mut log = Self {
            directory: directory.to_path_buf(),
            file: None,
            length: 0,
            limit,
        };
        log.open_current()?;
        Ok(log)
    }

    fn open_current(&mut self) -> io::Result<()> {
        let path = self.directory.join(FILE_NAME);
        check_regular_or_missing(&path)?;
        let mut options = OpenOptions::new();
        options.create(true).write(true).read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        let mut length = file.metadata()?.len();
        if length > self.limit {
            file.set_len(0)?;
            length = 0;
        } else if length > 0 {
            // A service interrupted during a write may leave a partial last line.
            let start = length.saturating_sub(4096);
            file.seek(SeekFrom::Start(start))?;
            let mut tail = vec![0; (length - start) as usize];
            file.read_exact(&mut tail)?;
            if tail.last() != Some(&b'\n') {
                length = tail
                    .iter()
                    .rposition(|byte| *byte == b'\n')
                    .map_or(0, |offset| start + offset as u64 + 1);
                file.set_len(length)?;
            }
        }
        file.seek(SeekFrom::Start(length))?;
        self.length = length;
        self.file = Some(file);
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        let previous = self.directory.join(PREVIOUS_NAME);
        if check_regular_or_missing(&previous)? {
            fs::remove_file(&previous)?;
        }
        drop(self.file.take());
        fs::rename(self.directory.join(FILE_NAME), previous)?;
        self.open_current()
    }
}

fn redirects(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn check_regular_or_missing(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() && !redirects(&metadata) => Ok(true),
        Ok(_) => Err(io::Error::other("invalid profile diagnostics file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

impl Write for RollingLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.limit {
            return Err(io::Error::other("diagnostics record exceeds file limit"));
        }
        if self.file.is_none() {
            self.open_current()?;
        }
        if self.length + bytes.len() as u64 > self.limit {
            self.rotate()?;
        }
        let file = self.file.as_mut().expect("opened current diagnostics file");
        let written = file.write(bytes)?;
        self.length += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = &mut self.file {
            file.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_log_bounds_files_and_serializes_only_diagnostics_fields() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("profile-diagnostics-{}", OperationReference::new()));
        let mut log = RollingLog::open(&directory, 24).unwrap();
        log.write_all(b"first record\n").unwrap();
        log.write_all(b"second record\n").unwrap();
        assert_eq!(
            fs::read(directory.join(PREVIOUS_NAME)).unwrap(),
            b"first record\n"
        );
        assert_eq!(
            fs::read(directory.join(FILE_NAME)).unwrap(),
            b"second record\n"
        );
        assert!(log.write_all(&[0u8; 25]).is_err());
        drop(log);

        let (writer, worker) =
            NonBlockingBuilder::default().finish(RollingLog::open(&directory, FILE_LIMIT).unwrap());
        let reference = OperationReference::new();
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(JsonLog(writer)),
            || {
                super::super::with_operation_reference(reference, || {
                    tracing::warn!(target: TARGET, operation = "perception", phase = "verify",
                    outcome = "deferred", retry_after_ms = 7u64, provider_body = "secret-sentinel",
                    private_text = "private-sentinel", "untrusted-format-sentinel");
                });
            },
        );
        drop(worker);
        let log = fs::read_to_string(directory.join(FILE_NAME)).unwrap();
        let row: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!(row["operation_ref"], reference.to_string());
        assert_eq!(row["retry_after_ms"], 7);
        assert!(!log.contains("sentinel"));
        assert_eq!(
            super::super::DiagnosticDetail::inference(
                reliquary_switchboard::RuntimeEndpointFailure::InvalidResponse,
            )
            .code(),
            super::super::DiagnosticCode::InferenceInvalidResponse,
        );
        let blocked = directory.join("file");
        fs::write(&blocked, b"existing file").unwrap();
        assert!(RollingLog::open(&blocked, FILE_LIMIT).is_err());
        assert_eq!(fs::read(blocked).unwrap(), b"existing file");
        fs::remove_dir_all(directory).unwrap();
    }
}
