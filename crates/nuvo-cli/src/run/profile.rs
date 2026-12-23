// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

use nuvo_cortex::{CortexHttp, Scope};
use nuvo_engine::{SkillRoot, SkillRootRef, SkillSource};
use nuvo_guard::{Rule, WorkspaceGuard};
use nuvo_journal::parse_unique;
use nuvo_loop::DirectRequest;
use nuvo_provider::{Catalogue, CredentialResolver, HttpTransport, ProviderClient, Url};
use nuvo_secrets::ExclusionFilter;
use rustix::{
    fs::{self, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{RunError, Selection, kos, live, standalone};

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
    skills_root_ref: Option<ManagedSkillProfile>,
    cortex: Option<live::Admission>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagedSkillProfile {
    path: String,
    bundle_sha256: String,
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
    run_profile(config_path, Entry::Standalone { task, skill })
}

pub(super) fn run_direct(config_path: &Path, request: DirectRequest) -> Result<u8, RunError> {
    run_profile(config_path, Entry::Direct(request))
}

pub(super) fn run_integrated(config: &Path, channel: kos::Channel) -> Result<u8, RunError> {
    run_profile(config, Entry::Integrated(channel))
}

enum Entry<'a> {
    Standalone {
        task: &'a Path,
        skill: Option<&'a str>,
    },
    Direct(DirectRequest),
    Integrated(kos::Channel),
}

fn run_profile(config_path: &Path, entry: Entry<'_>) -> Result<u8, RunError> {
    let config = open_private(config_path)?;
    let bytes = read_private(&config, MAX_CONFIG)?;
    let profile: Profile = serde_json::from_value(parse_unique(&bytes).ok_or(RunError::Config)?)
        .map_err(|_| RunError::Config)?;
    if profile.schema_version != 1
        || profile.workspace == Path::new("/")
        || profile.workspace == profile.journal_root
        || (profile.skills_root_ref.is_some()
            && (profile.skills_root.is_some() || profile.skills_lock_sha256.is_some()))
    {
        return Err(RunError::Config);
    }
    if !nuvo_provider::is_chosen_model_id(&profile.requested_model) {
        return Err(RunError::Config);
    }
    let direct = match &entry {
        Entry::Direct(_) => Some(profile.cortex.as_ref().ok_or(RunError::Contract)?),
        Entry::Standalone { .. } | Entry::Integrated(_) => None,
    };
    let cortex_file = direct
        .map(|admission| {
            if !admission.exclusive_round
                || admission.binding_generation == 0
                || profile.credential_file.as_ref() == Some(&admission.token_file)
                || &admission.token_file == config_path
            {
                return Err(RunError::Authority);
            }
            check_credential_name(&admission.token_file)?;
            open_private(&admission.token_file)
        })
        .transpose()?;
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
    let cortex_token = cortex_file.as_ref().map(load_credential).transpose()?;
    if cortex_token.is_some() && cortex_token == value {
        return Err(RunError::Authority);
    }
    let filter = ExclusionFilter::new(value.as_deref().into_iter().chain(cortex_token.as_deref()))
        .map_err(|_| RunError::Config)?;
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
    if let Some(admission) = direct {
        protect(
            &mut protected,
            &profile.workspace,
            &admission.token_file,
            false,
        )?;
    }
    let mut private = vec![config, journal.try_clone().map_err(|_| RunError::Config)?];
    private.extend(credential);
    private.extend(cortex_file);
    let guard = WorkspaceGuard::from_directory(
        &profile.workspace,
        workspace,
        &read,
        &write,
        &protected,
        private,
    )
    .map_err(|_| RunError::Authority)?;
    let digest = Sha256::digest(&bytes).into();
    let managed = profile.skills_root_ref.as_ref().map(|source| SkillRootRef {
        path: &source.path,
        bundle_sha256: &source.bundle_sha256,
    });
    let mut selection = Selection {
        wire,
        provider: provider_label,
        model: &profile.requested_model,
        profile: Some(digest),
        skill: managed.map(|source| (SkillSource::Managed(source), source.slug())),
    };
    match entry {
        Entry::Standalone { task, skill } => {
            if let Some(slug) = skill {
                let source = match managed {
                    Some(source) => SkillSource::Managed(source),
                    None => {
                        SkillSource::Legacy(profile.skills_root.as_deref().map(|path| SkillRoot {
                            path,
                            lock_sha256: profile.skills_lock_sha256.as_deref(),
                        }))
                    }
                };
                selection.skill = Some((source, slug));
            }
            standalone(bound, guard, journal, task, filter, selection)
        }
        Entry::Integrated(channel) => {
            let source = managed.ok_or(RunError::Authority)?;
            if !profile.write.is_empty() {
                return Err(RunError::Authority);
            }
            let mut read_set = profile
                .read
                .iter()
                .map(|rule| match rule {
                    ScopeRule::File(path) | ScopeRule::Tree(path) => path.clone(),
                })
                .collect::<Vec<_>>();
            read_set.sort_by_cached_key(|name| json!(name).to_string());
            let verified = kos::ProfileBinding {
                sha256: format!("{:x}", Sha256::digest(&bytes)),
                read_set,
                slot: profile.slot.clone(),
                credential_ref: reference.unwrap_or("loopback-without-key"),
                skill: json!({"slug":source.slug(),"sha256":source.bundle_sha256}),
                chosen_model: json!({"wire":wire.as_str(),"provider":provider_label,
                    "model":profile.requested_model}),
            };
            kos::serve(bound, guard, journal, filter, selection, verified, channel)
        }
        Entry::Direct(request) => {
            let admission = direct.ok_or(RunError::Contract)?;
            let scope = Scope::new(&admission.project, &admission.role, &admission.worker)
                .ok_or(RunError::Authority)?;
            let token = cortex_token.as_deref().ok_or(RunError::Authority)?;
            let client = CortexHttp::connect(
                &admission.endpoint,
                scope.clone(),
                &admission.worker_id,
                admission.act_tasks.keys().cloned().collect(),
                &admission.expires_utc,
                token,
            )
            .map_err(|_| RunError::Authority)?;
            let driver = live::Driver::new(
                bound,
                guard,
                journal,
                admission,
                filter,
                selection,
                client.deadline(),
            );
            live::run(request, scope, client, driver)
        }
    }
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
    journal_directory(path, true)
}

pub(super) fn control_root(config: &Path) -> Result<File, RunError> {
    let bytes = read_private(&open_private(config)?, MAX_CONFIG)?;
    let value = parse_unique(&bytes).ok_or(RunError::Config)?;
    if value["schema_version"] != 1 {
        return Err(RunError::Config);
    }
    let path = value["journal_root"].as_str().ok_or(RunError::Config)?;
    journal_directory(Path::new(path), false)
}

fn journal_directory(path: &Path, create: bool) -> Result<File, RunError> {
    let directory = open_absolute(path, true, create)?;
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
