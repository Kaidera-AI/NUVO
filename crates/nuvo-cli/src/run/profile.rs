// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

use nuvo_engine::SkillRoot;
use nuvo_guard::{Rule, WorkspaceGuard};
use nuvo_journal::parse_unique;
use nuvo_provider::{Catalogue, CredentialResolver, HttpTransport, ProviderClient, Url};
use nuvo_secrets::ExclusionFilter;
use rustix::{
    fs::{self, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{RunError, Selection, standalone};

const MAX_CONFIG: u64 = 256 * 1024;
const MAX_CREDENTIAL: u64 = 4096;
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    schema_version: u8,
    workspace: PathBuf,
    journal_root: PathBuf,
    provider_catalogue: Value,
    slot: String,
    requested_model: String,
    #[serde(default)]
    read: Vec<ScopeRule>,
    #[serde(default)]
    write: Vec<ScopeRule>,
    #[serde(default)]
    protected: Vec<ScopeRule>,
    credential_file: Option<PathBuf>,
    skills_root: Option<String>,
    skills_lock_sha256: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ScopeRule {
    File(String),
    Tree(String),
}

impl ScopeRule {
    fn rule(&self) -> Rule<'_> {
        match self {
            Self::File(name) => Rule::File(name),
            Self::Tree(name) => Rule::Tree(name),
        }
    }
}

pub(super) fn run(config_path: &Path, task: &Path, skill: Option<&str>) -> Result<u8, RunError> {
    let config = open_private(config_path)?;
    let bytes = read_private(&config, MAX_CONFIG)?;
    let profile: Profile = serde_json::from_value(parse_unique(&bytes).ok_or(RunError::Config)?)
        .map_err(|_| RunError::Config)?;
    if profile.schema_version != 1
        || profile.workspace == Path::new("/")
        || profile.workspace == profile.journal_root
    {
        return Err(RunError::Config);
    }
    if !nuvo_provider::is_chosen_model_id(&profile.requested_model) {
        return Err(RunError::Config);
    }
    let workspace = WorkspaceGuard::open_workspace_directory(&profile.workspace)
        .map_err(RunError::Workspace)?;
    let journal = private_journal(&profile.journal_root)?;
    let catalogue_bytes =
        serde_json::to_vec(&profile.provider_catalogue).map_err(|_| RunError::Config)?;
    let catalogue = Catalogue::from_json(&catalogue_bytes).map_err(|_| RunError::Config)?;
    let (destination, wire, provider_label) =
        catalogue.binding(&profile.slot).ok_or(RunError::Config)?;

    let credential = profile
        .credential_file
        .as_deref()
        .map(|path| {
            check_credential_name(path)?;
            open_private(path)
        })
        .transpose()?;
    let value = credential.as_ref().map(load_credential).transpose()?;
    let filter = ExclusionFilter::new(value.as_deref()).map_err(|_| RunError::Config)?;
    let reference = value.as_ref().map(|_| "admitted-provider-file");
    let resolver = BoundCredential {
        reference,
        slot: &profile.slot,
        destination,
        value: value.as_deref(),
    };
    let transport = HttpTransport::new().map_err(|_| RunError::Config)?;
    let bound = ProviderClient::bind(
        &catalogue,
        &profile.slot,
        &profile.requested_model,
        reference,
        transport,
        resolver,
    )
    .map_err(|_| RunError::Config)?;

    let read = profile.read.iter().map(ScopeRule::rule).collect::<Vec<_>>();
    let write = profile
        .write
        .iter()
        .map(ScopeRule::rule)
        .collect::<Vec<_>>();
    let mut protected = profile
        .protected
        .iter()
        .map(ScopeRule::rule)
        .collect::<Vec<_>>();
    protect(
        &mut protected,
        &profile.workspace,
        &profile.journal_root,
        true,
    )?;
    protect(&mut protected, &profile.workspace, config_path, false)?;
    if let Some(token_path) = &profile.credential_file {
        protect(&mut protected, &profile.workspace, token_path, false)?;
    }
    let mut private = vec![config, journal.try_clone().map_err(|_| RunError::Config)?];
    private.extend(credential);
    let guard = WorkspaceGuard::from_directory(
        &profile.workspace,
        workspace,
        &read,
        &write,
        &protected,
        private,
    )
    .map_err(|_| RunError::Authority)?;
    standalone(
        bound,
        guard,
        journal,
        task,
        filter,
        Selection {
            wire,
            provider: provider_label,
            model: &profile.requested_model,
            profile: Some(Sha256::digest(&bytes).into()),
            skill: skill.map(|slug| {
                (
                    profile.skills_root.as_deref().map(|path| SkillRoot {
                        path,
                        lock_sha256: profile.skills_lock_sha256.as_deref(),
                    }),
                    slug,
                )
            }),
        },
    )
}

fn protect<'a>(
    rules: &mut Vec<Rule<'a>>,
    workspace: &Path,
    absolute: &'a Path,
    tree: bool,
) -> Result<(), RunError> {
    if let Ok(relative) = absolute.strip_prefix(workspace) {
        let name = relative
            .to_str()
            .filter(|name| !name.is_empty())
            .ok_or(RunError::Config)?;
        rules.push(if tree {
            Rule::Tree(name)
        } else {
            Rule::File(name)
        });
    }
    Ok(())
}

struct BoundCredential<'a> {
    reference: Option<&'a str>,
    slot: &'a str,
    destination: &'a Url,
    value: Option<&'a str>,
}

impl CredentialResolver for BoundCredential<'_> {
    fn resolve(&mut self, reference: &str, slot: &str, destination: &Url) -> Option<String> {
        if self.reference != Some(reference) || self.slot != slot || self.destination != destination
        {
            return None;
        }
        self.value.map(str::to_owned)
    }
}

fn check_credential_name(path: &Path) -> Result<(), RunError> {
    // Credential custody uses a dedicated reference file.
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_none_or(|name| {
            name.eq_ignore_ascii_case(".env") || name.to_ascii_lowercase().starts_with(".env.")
        })
    {
        return Err(RunError::Config);
    }
    Ok(())
}

fn load_credential(file: &File) -> Result<String, RunError> {
    let bytes = read_private(file, MAX_CREDENTIAL)?;
    let value = std::str::from_utf8(&bytes)
        .map_err(|_| RunError::Config)?
        .trim_end_matches(['\r', '\n']);
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(RunError::Config);
    }
    Ok(value.to_owned())
}

fn open_private(path: &Path) -> Result<File, RunError> {
    let file = open_absolute(path, false, false)?;
    let meta = file.metadata().map_err(|_| RunError::Config)?;
    if meta.uid() != geteuid().as_raw() || meta.mode() & 0o7177 != 0 || meta.nlink() != 1 {
        return Err(RunError::Config);
    }
    Ok(file)
}

fn read_private(file: &File, limit: u64) -> Result<Vec<u8>, RunError> {
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| RunError::Config)?;
    if bytes.len() as u64 > limit {
        return Err(RunError::Config);
    }
    Ok(bytes)
}

pub(super) fn private_journal(path: &Path) -> Result<File, RunError> {
    let directory = open_absolute(path, true, true)?;
    let meta = directory.metadata().map_err(|_| RunError::Config)?;
    if meta.uid() != geteuid().as_raw() || meta.mode() & 0o7077 != 0 {
        return Err(RunError::Config);
    }
    Ok(directory)
}

fn open_absolute(path: &Path, directory: bool, create_final: bool) -> Result<File, RunError> {
    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) || parts.peek().is_none() {
        return Err(RunError::Config);
    }
    let mut current =
        File::from(fs::open("/", DIR_FLAGS, Mode::empty()).map_err(|_| RunError::Config)?);
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(RunError::Config);
        };
        let last = parts.peek().is_none();
        let want_directory = directory || !last;
        let flags = if want_directory {
            DIR_FLAGS
        } else {
            FILE_FLAGS
        };
        if last && create_final {
            match fs::mkdirat(
                &current,
                Path::new(name),
                Mode::RUSR | Mode::WUSR | Mode::XUSR,
            ) {
                Ok(()) => current.sync_all().map_err(|_| RunError::Config)?,
                Err(Errno::EXIST) => {}
                Err(_) => return Err(RunError::Config),
            }
        }
        current = File::from(
            fs::openat(&current, Path::new(name), flags, Mode::empty())
                .map_err(|_| RunError::Config)?,
        );
    }
    let meta = current.metadata().map_err(|_| RunError::Config)?;
    if (directory && !meta.is_dir()) || (!directory && !meta.is_file()) {
        return Err(RunError::Config);
    }
    Ok(current)
}
