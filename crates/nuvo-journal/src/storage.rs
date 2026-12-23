// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use nuvo_secrets::{ExclusionFilter, FilterError, Sink};
use rustix::{
    fs::{AtFlags, Mode, OFlags, RenameFlags, mkdirat, open, openat, renameat_with, unlinkat},
    io::Errno,
    process::geteuid,
};
use serde_json::{Value, json};

use crate::schema::{parse_unique, valid_event, valid_identity};

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const MAX_EVENT_BYTES: usize = 1_048_576;
const OPEN_PRIVATE: OFlags = OFlags::NOFOLLOW
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);
const OPEN_DIRECTORY: OFlags = OPEN_PRIVATE.union(OFlags::DIRECTORY).union(OFlags::RDONLY);
const FILE_MODE: Mode = Mode::RUSR.union(Mode::WUSR);
const DIRECTORY_MODE: Mode = FILE_MODE.union(Mode::XUSR);
const RECEIPT: &str = "receipt.json";
static RECEIPT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JournalError {
    Io(io::ErrorKind),
    UnsafeStorage,
    LeaseUnavailable,
    LeaseExhausted,
    PoisonedWriter,
    InvalidIdentity,
    InvalidEvent,
    InvalidSequence,
    InvalidLease,
    UncertainTail,
    InvalidEffect,
    ReceiptConflict,
    Filter(FilterError),
}

impl From<io::Error> for JournalError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

impl From<FilterError> for JournalError {
    fn from(error: FilterError) -> Self {
        Self::Filter(error)
    }
}

/// Owns the run lock for its lifetime. Downstream effect and return adapters
/// borrow the writer while operating, so reopening cannot overlap them.
pub struct Writer {
    directory: File,
    log: File,
    _lock: File,
    identity: Value,
    generation: u64,
    committed: Vec<Value>,
    filter: ExclusionFilter,
    poisoned: bool,
}

impl Writer {
    /// The trusted caller supplies an owner-only root and admitted identity.
    pub fn acquire(
        root: &Path,
        identity: Value,
        timestamp: &str,
        filter: ExclusionFilter,
    ) -> Result<Self, JournalError> {
        let root = open(root, OPEN_DIRECTORY, Mode::empty()).map_err(storage_error)?;
        Self::acquire_at(File::from(root), identity, timestamp, filter)
    }

    /// Use the caller's validated directory without resolving its name again.
    pub fn acquire_at(
        root: File,
        identity: Value,
        timestamp: &str,
        filter: ExclusionFilter,
    ) -> Result<Self, JournalError> {
        if !valid_identity(&identity) {
            return Err(JournalError::InvalidIdentity);
        }
        filter.check_value(Sink::Journal, &identity)?;
        let run = identity["run_id"]
            .as_str()
            .ok_or(JournalError::InvalidIdentity)?;
        // Integrated run IDs may use the contract's bare identifier grammar.
        // Use a prefix to keep any admitted identifier a single safe component.
        let name = format!("run-{run}");
        let root = checked_directory(root)?;
        match mkdirat(&root, name.as_str(), DIRECTORY_MODE) {
            Ok(()) => root.sync_all()?,
            Err(Errno::EXIST) => {}
            Err(error) => return Err(storage_error(error)),
        }
        let directory =
            openat(&root, name.as_str(), OPEN_DIRECTORY, Mode::empty()).map_err(storage_error)?;
        let directory = checked_directory(File::from(directory))?;

        let lock = open_private(&directory, "writer.lock", OFlags::RDWR | OFlags::CREATE)?;
        lock.try_lock()
            .map_err(|_| JournalError::LeaseUnavailable)?;
        let log = open_private(
            &directory,
            "journal.jsonl",
            OFlags::RDWR | OFlags::CREATE | OFlags::APPEND,
        )?;
        let (committed, generation) = read_prefix(&log, &identity, &filter)?;

        let mut writer = Self {
            directory,
            log,
            _lock: lock,
            identity,
            generation,
            committed,
            filter,
            poisoned: false,
        };
        let next = generation
            .checked_add(1)
            .filter(|n| *n <= MAX_SAFE_INTEGER)
            .ok_or(JournalError::LeaseExhausted)?;
        writer.append(
            "nuvo",
            "lease_acquired",
            timestamp,
            json!({"previous_generation":generation}),
            next,
        )?;
        writer.directory.sync_all()?;
        Ok(writer)
    }

    pub fn identity(&self) -> &Value {
        &self.identity
    }

    /// Use the same verified run directory for local turn control.
    pub fn run_directory(&self) -> Result<File, JournalError> {
        Ok(self.directory.try_clone()?)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn events(&self) -> &[Value] {
        &self.committed
    }

    pub fn filter(&self) -> &ExclusionFilter {
        &self.filter
    }

    pub fn ensure_healthy(&self) -> Result<(), JournalError> {
        if self.poisoned {
            Err(JournalError::PoisonedWriter)
        } else {
            Ok(())
        }
    }

    pub fn append_fact(
        &mut self,
        actor: &str,
        event: &str,
        timestamp: &str,
        data: Value,
    ) -> Result<u64, JournalError> {
        if event == "lease_acquired" {
            return Err(JournalError::InvalidLease);
        }
        self.append(actor, event, timestamp, data, self.generation)
    }

    fn append(
        &mut self,
        actor: &str,
        event: &str,
        timestamp: &str,
        data: Value,
        generation: u64,
    ) -> Result<u64, JournalError> {
        self.ensure_healthy()?;
        let seq = self.committed.len() as u64 + 1;
        let record = json!({
            "schema_version":1, "seq":seq, "timestamp":timestamp, "identity":self.identity,
            "lease_generation":generation, "actor":actor, "event":event, "data":data,
        });
        let mut line = self.filter.encode(Sink::Journal, &record)?;
        if line.len() > MAX_EVENT_BYTES
            || parse_unique(&line).as_ref() != Some(&record)
            || !valid_event(&record)
        {
            return Err(JournalError::InvalidEvent);
        }
        let generation = check_position(&record, self.committed.len(), self.generation)?;
        line.push(b'\n');
        if let Err(error) = self.log.write_all(&line).and_then(|()| self.log.sync_all()) {
            self.poisoned = true;
            return Err(error.into());
        }
        self.generation = generation;
        self.committed.push(record);
        Ok(seq)
    }

    pub fn read_receipt(&self) -> Result<Option<Vec<u8>>, JournalError> {
        self.ensure_healthy()?;
        read_receipt(&self.directory, &self.filter)
    }

    /// Install immutable filtered receipt bytes without replacing prior bytes.
    /// The receipt crate validates the projection and then records its seal.
    pub fn store_receipt(&mut self, bytes: &[u8]) -> Result<(), JournalError> {
        if let Some(previous) = self.read_receipt()? {
            return if previous == bytes {
                // An earlier process may have died after install but before
                // syncing the directory. Re-establish durability before seal.
                self.directory.sync_all().map_err(Into::into)
            } else {
                Err(JournalError::ReceiptConflict)
            };
        }
        let value = parse_unique(bytes).ok_or(JournalError::ReceiptConflict)?;
        self.filter.check_value(Sink::Receipt, &value)?;
        self.filter.check_bytes(Sink::Receipt, bytes)?;
        let (name, mut pending) = create_pending_receipt(&self.directory)?;
        let result = (|| {
            pending.write_all(bytes)?;
            pending.sync_all()?;
            match renameat_with(
                &self.directory,
                name.as_str(),
                &self.directory,
                RECEIPT,
                RenameFlags::NOREPLACE,
            ) {
                Ok(()) => {}
                Err(Errno::EXIST) => return Err(JournalError::ReceiptConflict),
                Err(error) => return Err(storage_error(error)),
            }
            let published = open_private(&self.directory, RECEIPT, OFlags::RDONLY)?.metadata()?;
            let written = pending.metadata()?;
            if (published.dev(), published.ino()) != (written.dev(), written.ino()) {
                return Err(JournalError::UnsafeStorage);
            }
            self.directory.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            // Failed or interrupted preparations never replace a sealed file.
            // unlinkat removes the staging name itself even if it is a link.
            let _ = unlinkat(&self.directory, name.as_str(), AtFlags::empty());
        }
        result
    }
}

/// Read owner-only journal evidence without acquiring or advancing a writer lease.
pub fn read_receipt_evidence(
    root: File,
    identity: &Value,
    filter: &ExclusionFilter,
) -> Result<(Vec<Value>, Vec<u8>), JournalError> {
    let directory = open_run_for_read(root, identity, filter)?;
    let records = read_owned_records(&directory, identity, filter)?;
    let receipt = read_receipt(&directory, filter)?.ok_or(JournalError::ReceiptConflict)?;
    Ok((records, receipt))
}

/// Read the recorded prefix without acquiring a writer lease.
pub fn read_run_records(
    root: File,
    identity: &Value,
    filter: &ExclusionFilter,
) -> Result<Vec<Value>, JournalError> {
    let directory = open_run_for_read(root, identity, filter)?;
    read_owned_records(&directory, identity, filter)
}

/// Confirm the visible prefix is durable without acquiring a writer generation.
pub fn read_synced_run_records(
    root: File,
    identity: &Value,
    filter: &ExclusionFilter,
) -> Result<Vec<Value>, JournalError> {
    let directory = open_run_for_read(root, identity, filter)?;
    let lease = open_private(&directory, "writer.lock", OFlags::RDONLY)?;
    lease
        .try_lock_shared()
        .map_err(|_| JournalError::LeaseUnavailable)?;
    let log = open_private(&directory, "journal.jsonl", OFlags::RDWR)?;
    // Even after a writer exits, the last complete line may have been left
    // before its sync. Synchronize under the shared lease before using it.
    log.sync_data()?;
    read_prefix(&log, identity, filter).map(|(records, _)| records)
}

fn open_run_for_read(
    root: File,
    identity: &Value,
    filter: &ExclusionFilter,
) -> Result<File, JournalError> {
    if !valid_identity(identity) {
        return Err(JournalError::InvalidIdentity);
    }
    filter.check_value(Sink::Journal, identity)?;
    let run = identity["run_id"]
        .as_str()
        .ok_or(JournalError::InvalidIdentity)?;
    let root = checked_directory(root)?;
    let name = format!("run-{run}");
    checked_directory(File::from(
        openat(&root, name.as_str(), OPEN_DIRECTORY, Mode::empty()).map_err(storage_error)?,
    ))
}

fn read_owned_records(
    directory: &File,
    identity: &Value,
    filter: &ExclusionFilter,
) -> Result<Vec<Value>, JournalError> {
    let log = open_private(directory, "journal.jsonl", OFlags::RDONLY)?;
    read_prefix(&log, identity, filter).map(|(records, _)| records)
}

fn read_prefix(
    log: &File,
    identity: &Value,
    filter: &ExclusionFilter,
) -> Result<(Vec<Value>, u64), JournalError> {
    // The read-only caller may race an append. Verify only the prefix visible
    // when this read began, including its final record delimiter.
    let mut reader = BufReader::new(log.take(log.metadata()?.len()));
    let mut committed = Vec::new();
    let mut generation = 0;
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader
            .by_ref()
            .take((MAX_EVENT_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)?
            == 0
        {
            break;
        }
        if line.pop() != Some(b'\n') {
            return Err(if line.len() >= MAX_EVENT_BYTES {
                JournalError::InvalidEvent
            } else {
                JournalError::UncertainTail
            });
        }
        filter.check_bytes(Sink::Journal, &line)?;
        let event = parse_unique(&line).ok_or(JournalError::InvalidEvent)?;
        filter.check_value(Sink::Journal, &event)?;
        if !valid_event(&event) || &event["identity"] != identity {
            return Err(JournalError::InvalidEvent);
        }
        generation = check_position(&event, committed.len(), generation)?;
        committed.push(event);
    }
    Ok((committed, generation))
}

fn read_receipt(
    directory: &File,
    filter: &ExclusionFilter,
) -> Result<Option<Vec<u8>>, JournalError> {
    match open_private(directory, RECEIPT, OFlags::RDONLY) {
        Ok(mut receipt) => {
            let mut bytes = Vec::new();
            receipt.read_to_end(&mut bytes)?;
            filter.check_bytes(Sink::Receipt, &bytes)?;
            Ok(Some(bytes))
        }
        Err(JournalError::Io(io::ErrorKind::NotFound)) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn check_position(
    record: &Value,
    count: usize,
    previous: u64,
) -> Result<u64, JournalError> {
    if record["seq"].as_u64() != Some(count as u64 + 1) {
        return Err(JournalError::InvalidSequence);
    }
    let generation = record["lease_generation"]
        .as_u64()
        .ok_or(JournalError::InvalidLease)?;
    if record["event"] == "lease_acquired" {
        let predecessor = record["data"]
            .get("previous_generation")
            .and_then(Value::as_u64);
        if Some(generation) != previous.checked_add(1) || predecessor.unwrap_or(0) != previous {
            return Err(JournalError::InvalidLease);
        }
    } else if previous == 0 || generation != previous {
        return Err(JournalError::InvalidLease);
    }
    Ok(generation)
}

fn checked_directory(directory: File) -> Result<File, JournalError> {
    let meta = directory.metadata()?;
    if !meta.is_dir() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o7077 != 0 {
        return Err(JournalError::UnsafeStorage);
    }
    Ok(directory)
}

fn open_private(directory: &File, name: &str, access: OFlags) -> Result<File, JournalError> {
    let fd = openat(directory, name, OPEN_PRIVATE | access, FILE_MODE).map_err(storage_error)?;
    let file = File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != geteuid().as_raw()
        || meta.mode() & 0o7177 != 0
        || meta.nlink() != 1
    {
        return Err(JournalError::UnsafeStorage);
    }
    Ok(file)
}

fn create_pending_receipt(directory: &File) -> Result<(String, File), JournalError> {
    for _ in 0..32 {
        let serial = RECEIPT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let name = format!(".receipt-{}-{serial}.pending", std::process::id());
        match open_private(
            directory,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        ) {
            Ok(file) => return Ok((name, file)),
            Err(JournalError::Io(io::ErrorKind::AlreadyExists)) => {}
            Err(error) => return Err(error),
        }
    }
    Err(JournalError::ReceiptConflict)
}

fn storage_error(error: Errno) -> JournalError {
    match error {
        Errno::LOOP | Errno::NOTDIR | Errno::ISDIR => JournalError::UnsafeStorage,
        _ => io::Error::from(error).into(),
    }
}

/// Validate an imported in-memory prefix independently of storage ownership.
/// This does not acquire a lease or authorize any write.
pub fn validate_records(events: &[Value], filter: &ExclusionFilter) -> Result<(), JournalError> {
    let identity = &events.first().ok_or(JournalError::InvalidEvent)?["identity"];
    let mut generation = 0;
    for (count, event) in events.iter().enumerate() {
        filter.check_value(Sink::Journal, event)?;
        if !valid_event(event) || &event["identity"] != identity {
            return Err(JournalError::InvalidEvent);
        }
        generation = check_position(event, count, generation)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, DirBuilder, OpenOptions},
        os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt, symlink},
        path::PathBuf,
    };

    use super::*;

    const TIME: &str = "2026-11-28T18:19:00Z";
    const RUN: &str = "01890abc-def0-7123-8abc-1234567890ab";
    const SENTINEL: &[u8] = b"synthetic storage fixture";

    fn temp() -> tempfile::TempDir {
        tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    }

    fn run_path(root: &Path) -> PathBuf {
        root.join(format!("run-{RUN}"))
    }

    fn private_dir(path: &Path) {
        DirBuilder::new().mode(0o700).create(path).unwrap();
    }

    fn fixture(path: &Path, mode: u32) {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(path)
            .unwrap()
            .write_all(SENTINEL)
            .unwrap();
    }

    fn writer(root: &Path) -> Result<Writer, JournalError> {
        Writer::acquire(
            root,
            json!({"mode":"standalone","run_id":RUN}),
            TIME,
            ExclusionFilter::default(),
        )
    }

    #[test]
    fn planted_symlinks_are_refused_at_each_storage_name() {
        for name in ["writer.lock", "journal.jsonl", RECEIPT] {
            let root = temp();
            let target = root.path().join("sentinel");
            fixture(&target, 0o600);
            let run = run_path(root.path());
            if name == RECEIPT {
                let mut journal = writer(root.path()).unwrap();
                symlink(&target, run.join(name)).unwrap();
                assert!(matches!(
                    journal.read_receipt(),
                    Err(JournalError::UnsafeStorage)
                ));
                assert_eq!(
                    journal.store_receipt(b"{}"),
                    Err(JournalError::UnsafeStorage)
                );
            } else {
                private_dir(&run);
                symlink(&target, run.join(name)).unwrap();
                assert!(matches!(
                    writer(root.path()),
                    Err(JournalError::UnsafeStorage)
                ));
            }
            assert_eq!(fs::read(target).unwrap(), SENTINEL);
        }
    }

    #[test]
    fn leaf_swapped_after_fixture_check_is_refused_by_open() {
        let root = temp();
        let directory = checked_directory(File::open(root.path()).unwrap()).unwrap();
        let target = root.path().join("sentinel");
        fixture(&target, 0o600);

        for (name, access) in [
            ("writer.lock", OFlags::RDWR | OFlags::CREATE),
            (
                "journal.jsonl",
                OFlags::RDWR | OFlags::CREATE | OFlags::APPEND,
            ),
            (RECEIPT, OFlags::RDONLY),
        ] {
            let leaf = root.path().join(name);
            fixture(&leaf, 0o600);
            assert!(fs::symlink_metadata(&leaf).unwrap().is_file());

            // This replaces the fixture after the check but before the
            // production open, without timing or competing threads.
            let replacement = root.path().join("replacement");
            symlink(&target, &replacement).unwrap();
            fs::rename(replacement, &leaf).unwrap();
            assert!(matches!(
                open_private(&directory, name, access),
                Err(JournalError::UnsafeStorage)
            ));
            assert_eq!(fs::read(&target).unwrap(), SENTINEL);
        }
    }

    #[test]
    fn descriptor_rejects_wrong_type_mode_and_extra_link() {
        let root = temp();
        let directory = checked_directory(File::open(root.path()).unwrap()).unwrap();

        private_dir(&root.path().join("directory"));
        fixture(&root.path().join("wide-mode"), 0o600);
        fs::set_permissions(
            root.path().join("wide-mode"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        fixture(&root.path().join("file"), 0o600);
        fs::hard_link(root.path().join("file"), root.path().join("extra-link")).unwrap();

        for name in ["directory", "wide-mode", "extra-link"] {
            assert!(matches!(
                open_private(&directory, name, OFlags::RDONLY),
                Err(JournalError::UnsafeStorage)
            ));
        }
    }

    #[test]
    fn run_directory_symlink_is_refused() {
        let root = temp();
        let target = root.path().join("sentinel-directory");
        private_dir(&target);
        symlink(&target, run_path(root.path())).unwrap();
        assert!(matches!(
            writer(root.path()),
            Err(JournalError::UnsafeStorage)
        ));
        assert!(!target.join("writer.lock").exists());
    }

    #[test]
    fn receipt_install_and_read_stay_with_open_directory() {
        let root = temp();
        let mut journal = writer(root.path()).unwrap();
        let run = run_path(root.path());
        let opened = root.path().join("opened-directory");
        fs::rename(&run, &opened).unwrap();
        private_dir(&run);
        fixture(&run.join(RECEIPT), 0o600);

        journal.store_receipt(br#"{"fixture":true}"#).unwrap();
        assert_eq!(
            journal.read_receipt().unwrap().as_deref(),
            Some(br#"{"fixture":true}"#.as_slice())
        );
        assert_eq!(
            journal.store_receipt(b"{}"),
            Err(JournalError::ReceiptConflict)
        );
        assert_eq!(fs::read(run.join(RECEIPT)).unwrap(), SENTINEL);
        assert_eq!(
            fs::read(opened.join(RECEIPT)).unwrap(),
            br#"{"fixture":true}"#
        );
    }

    #[test]
    fn writes_use_the_supplied_root_handle() {
        let directory = temp();
        let root = File::open(directory.path()).unwrap();
        let id = "01890abc-def0-7123-8abc-1234567890a1";
        let writer = Writer::acquire_at(
            root,
            json!({"mode":"standalone","run_id":id}),
            "2026-11-28T00:00:00Z",
            ExclusionFilter::default(),
        )
        .unwrap();
        assert_eq!(writer.generation(), 1);
        assert!(
            directory
                .path()
                .join(format!("run-{id}/journal.jsonl"))
                .is_file()
        );
    }
}
