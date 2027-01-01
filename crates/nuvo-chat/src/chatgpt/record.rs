// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The one file of a sign-in. Only its owner can read it, and it is always whole.

use std::{
    env,
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::rand::{SecureRandom, SystemRandom};
use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock, open},
    process::geteuid,
};
use serde::{Deserialize, Serialize};

/// A name that begins like this is asked about before a model may open it.
const FILE: &str = "credentials-chatgpt.json";
const NEXT: &str = "credentials-chatgpt.next";
const LOCK: &str = "credentials-chatgpt.lock";
const HOST: &str = "host-id";
const LONGEST: u64 = 256 * 1024;
/// A token is renewed this long before its end: a request may take a while to start.
const EARLY: u64 = 300;

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct Record {
    /// Who gave the sign-in. The tokens go there and nowhere else.
    pub issuer: String,
    /// The number of NUVO's registration for this person and workspace. It outlives a sign-out.
    pub client_id: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Both are empty after a sign-out, and when the maker of the plan ended the sign-in.
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// In seconds since 1970.
    #[serde(default)]
    pub expires_at: u64,
    #[serde(default)]
    pub refresh_from: u64,
}

impl Record {
    pub(crate) fn signed_in(&self) -> bool {
        !self.access_token.is_empty()
    }

    pub(crate) fn allows(&self, right: &str) -> bool {
        self.scopes.iter().any(|scope| scope == right)
    }

    /// The token needs no renewal yet, or may not have one yet.
    pub(crate) fn fresh(&self, now: u64) -> bool {
        self.signed_in()
            && (now + EARLY < self.expires_at || now < self.refresh_from && self.lives(now))
    }

    pub(crate) fn lives(&self, now: u64) -> bool {
        self.signed_in() && now + 30 < self.expires_at
    }

    pub(crate) fn forget_tokens(&mut self) {
        self.access_token.clear();
        self.refresh_token.clear();
        (self.expires_at, self.refresh_from) = (0, 0);
    }
}

/// The person's own file, and nobody else has a right to it.
fn private(info: &fs::Metadata) -> bool {
    info.is_file() && info.uid() == geteuid().as_raw() && info.mode() & 0o077 == 0
}

/// The folder of the file. An app that keeps several accounts gives each a folder of its own.
#[derive(Clone, Debug)]
pub(crate) struct Place(PathBuf);

impl Place {
    /// In `data_home`, else where the environment has the data of all programs.
    pub(crate) fn new(data_home: Option<&Path>) -> Result<Self, String> {
        let given = data_home.map(Path::to_path_buf).or_else(|| {
            env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|folder| folder.is_absolute())
        });
        let folder = match given {
            Some(folder) if folder.is_absolute() => folder,
            Some(_) => return Err("The folder of a sign-in must be a whole path.".into()),
            None => env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute())
                .ok_or("HOME is not set.")?
                .join(".local/share"),
        };
        Ok(Self(folder.join("nuvo")))
    }

    pub(crate) fn folder(&self) -> &Path {
        &self.0
    }

    pub(crate) fn read(&self) -> Result<Option<Record>, String> {
        let unreadable = |_| "The file of the ChatGPT sign-in cannot be read. Sign in again.";
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = match open(self.0.join(FILE), flags, Mode::empty()) {
            Ok(file) => File::from(file),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(error) => return Err(unreadable(error.into()).into()),
        };
        // NUVO never writes it for others. So a file that others can read or own is not its file.
        let info = file.metadata().map_err(unreadable)?;
        if !private(&info) {
            return Err("The file of the ChatGPT sign-in is open to other people of this computer. Sign in again.".into());
        }
        let mut text = String::new();
        file.take(LONGEST)
            .read_to_string(&mut text)
            .map_err(unreadable)?;
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|_| unreadable(io::ErrorKind::InvalidData.into()).into())
    }

    /// One program at a time renews or changes the sign-in, until the returned file is dropped.
    pub(crate) fn lock(&self) -> Result<File, String> {
        let failed = |error: io::Error| format!("The ChatGPT sign-in could not be kept: {error}");
        self.make().map_err(failed)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits().cast_signed())
            .open(self.0.join(LOCK))
            .map_err(failed)?;
        flock(&file, FlockOperation::LockExclusive).map_err(|error| failed(error.into()))?;
        Ok(file)
    }

    /// Only while the lock is held. A computer that goes off leaves the old file or the new one.
    pub(crate) fn write(&self, record: &Record) -> Result<(), String> {
        let write = || -> io::Result<()> {
            let next = self.0.join(NEXT);
            match fs::remove_file(&next) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&next)?;
            file.write_all(&serde_json::to_vec_pretty(record)?)?;
            file.sync_all()?;
            fs::rename(&next, self.0.join(FILE))?;
            File::open(&self.0)?.sync_all()
        };
        write().map_err(|error| format!("The ChatGPT sign-in could not be kept: {error}"))?;
        // Some disks give every file to everybody, whatever a program asks for.
        let file = self.0.join(FILE);
        if fs::symlink_metadata(&file).is_ok_and(|info| !private(&info)) {
            let _ = fs::remove_file(&file);
            return Err(format!(
                "The disk with {} cannot keep a file for you alone, so NUVO keeps no ChatGPT sign-in there. Set XDG_DATA_HOME to a folder on another disk and sign in again.",
                self.0.display()
            ));
        }
        Ok(())
    }

    fn make(&self) -> io::Result<()> {
        if let Ok(info) = self.0.metadata()
            && info.is_dir()
        {
            if info.uid() != geteuid().as_raw() {
                return Err(io::Error::other("its folder belongs to somebody else"));
            }
            // Whoever can write in the folder can put another sign-in in the place of this one.
            if info.mode() & 0o022 != 0 {
                fs::set_permissions(&self.0, Permissions::from_mode(info.mode() & 0o755))?;
            }
            return Ok(());
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.0)
    }
}

/// The number of this installation. It says nothing about the person or the computer, and it stays
/// when another account signs in.
pub(crate) fn host_id(home: &Path) -> Result<String, String> {
    let failed = |error: io::Error| format!("NUVO could not keep its number: {error}");
    let path = home.join(HOST);
    let read = || {
        fs::read_to_string(&path)
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| text.starts_with("urn:uuid:") && text.len() == 45)
    };
    if let Some(id) = read() {
        return Ok(id);
    }
    let mut bytes: [u8; 16] = random()?;
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let id = format!(
        "urn:uuid:{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    );
    fs::create_dir_all(home).map_err(failed)?;
    let mut file = tempfile_in(home).map_err(failed)?;
    file.1.write_all(id.as_bytes()).map_err(failed)?;
    file.1.sync_all().map_err(failed)?;
    // Another NUVO may have been quicker: its number counts then. A broken file is replaced.
    if fs::hard_link(&file.0, &path).is_err() && read().is_none() {
        fs::rename(&file.0, &path).map_err(failed)?;
    }
    let _ = fs::remove_file(&file.0);
    read().ok_or_else(|| "NUVO could not keep its number.".into())
}

fn tempfile_in(home: &Path) -> io::Result<(PathBuf, File)> {
    let name = format!(
        "{HOST}.{}",
        word().map_err(|error| io::Error::other(error.to_owned()))?
    );
    let path = home.join(name);
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)?;
    Ok((path, file))
}

fn random<const N: usize>() -> Result<[u8; N], &'static str> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "This computer gave no random number.")?;
    Ok(bytes)
}

/// A word that nobody can guess.
pub(crate) fn word() -> Result<String, &'static str> {
    Ok(URL_SAFE_NO_PAD.encode(random::<32>()?))
}
