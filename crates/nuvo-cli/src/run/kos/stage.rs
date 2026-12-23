// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
};

use nuvo_cli::rpc::{Stage, StoreError, digest};
use nuvo_journal::{Writer, parse_unique};
use nuvo_secrets::Sink;
use rustix::{
    fs::{self, AtFlags, Mode, OFlags, RenameFlags},
    io::Errno,
    process::geteuid,
};
use serde_json::Value;
use uuid::Uuid;

const FLAGS: OFlags = OFlags::NOFOLLOW
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);
const PRIVATE: Mode = Mode::RUSR.union(Mode::WUSR);
const LIMIT: u64 = 2 * 1024 * 1024;

pub(super) fn store(writer: &Writer, payload: &Value) -> Result<String, StoreError> {
    let dir = writer.run_directory().map_err(|_| StoreError)?;
    writer
        .filter()
        .check_value(Sink::Journal, payload)
        .map_err(|_| StoreError)?;
    let bytes = serde_json_canonicalizer::to_vec(payload).map_err(|_| StoreError)?;
    if bytes.len() as u64 > LIMIT {
        return Err(StoreError);
    }
    writer
        .filter()
        .check_bytes(Sink::Journal, &bytes)
        .map_err(|_| StoreError)?;
    let input_ref = format!("rpc-input-{}", digest(&bytes));
    let temporary = format!(".rpc-input-{}.pending", Uuid::now_v7());
    let handle = fs::openat(
        &dir,
        temporary.as_str(),
        FLAGS | OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
        PRIVATE,
    )
    .map_err(|_| StoreError)?;
    let mut handle = File::from(handle);
    let result = (|| {
        handle.write_all(&bytes).map_err(|_| StoreError)?;
        handle.sync_all().map_err(|_| StoreError)?;
        match fs::renameat_with(
            &dir,
            temporary.as_str(),
            &dir,
            input_ref.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(Errno::EXIST) if read(&dir, &input_ref)? == bytes => {}
            Err(_) => return Err(StoreError),
        }
        dir.sync_all().map_err(|_| StoreError)
    })();
    let _ = fs::unlinkat(&dir, temporary.as_str(), AtFlags::empty());
    result?;
    Ok(input_ref)
}

pub(super) fn load(writer: &Writer, stage: &Stage) -> Result<Value, StoreError> {
    let dir = writer.run_directory().map_err(|_| StoreError)?;
    let sha = &stage.input_sha256;
    if sha.len() != 64
        || !sha.bytes().all(|byte| byte.is_ascii_hexdigit())
        || stage.input_ref != format!("rpc-input-{sha}")
    {
        return Err(StoreError);
    }
    let bytes = read(&dir, &stage.input_ref)?;
    if digest(&bytes) != *sha {
        return Err(StoreError);
    }
    writer
        .filter()
        .check_bytes(Sink::Journal, &bytes)
        .map_err(|_| StoreError)?;
    parse_unique(&bytes).ok_or(StoreError)
}

fn read(dir: &File, name: &str) -> Result<Vec<u8>, StoreError> {
    let file = File::from(
        fs::openat(dir, name, FLAGS | OFlags::RDONLY, Mode::empty()).map_err(|_| StoreError)?,
    );
    let meta = file.metadata().map_err(|_| StoreError)?;
    if !meta.is_file()
        || meta.uid() != geteuid().as_raw()
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
    {
        return Err(StoreError);
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| StoreError)?;
    if bytes.len() as u64 > LIMIT {
        return Err(StoreError);
    }
    Ok(bytes)
}
