// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

use rustix::fs::{Access, AtFlags, Dir, FileType, Mode, OFlags, access, openat, statat};

use crate::{files, store::output::OutputDir, tools::ToolError};

#[cfg(test)]
mod descriptors;
#[cfg(any(test, target_os = "macos"))]
mod private;
#[cfg(any(test, not(target_os = "linux")))]
mod rules;
mod secrets;
pub(crate) use secrets::{LOOK, OrderSecrets, SecretPaths, Span, Unsaved, disk_now};
/// How each system closes the box: bubblewrap on Linux, sandbox-exec on a Mac.
#[cfg_attr(target_os = "linux", path = "sandbox/linux.rs")]
#[cfg_attr(not(target_os = "linux"), path = "sandbox/mac.rs")]
mod system;
pub(crate) use system::EndNote;
#[cfg(target_os = "macos")]
pub(crate) use system::clean_leftovers;
#[cfg(target_os = "macos")]
pub use system::end_box_when_left;

/// Each one is held open for the box, or is a rule of its own there.
const MAX_PROJECTS: usize = 200;
const REVIEW_SCAN_LIMIT: Duration = Duration::from_secs(2);
const MAX_REVIEW_ENTRIES: usize = 200_000;
pub(crate) const REVIEW_WITHOUT_BASH: &str = "NUVO could not check the whole project for private files, so use the read tool for this review.";

/// Only installed programs and downloaded packages are shown in the copy.
const HOME_TOOLS: &[(&str, &[&str])] = &[
    (".bun", &["bin", "install"]),
    (".cache", &["pip/wheels", "pypoetry/virtualenvs", "uv"]),
    (".cargo", &["bin", "env", "git", "registry"]),
    (".deno", &["bin"]),
    (
        ".dotnet",
        &[
            "dotnet",
            "host/fxr",
            "packs",
            "sdk",
            "sdk-manifests",
            "shared",
            "templates",
            "tools",
        ],
    ),
    (".fnm", &["node-versions"]),
    (".gem", &["ruby"]),
    (".ghcup", &["bin", "ghc", "hls"]),
    (".gradle", &["caches", "wrapper"]),
    (".local", &["bin", "lib", "share/virtualenvs"]),
    (".local/share/fnm", &["node-versions"]),
    (".local/share/mise", &["installs", "shims"]),
    (
        ".local/share/pnpm",
        &[".tools", "bin", "pnpm", "pnpx", "store"],
    ),
    (".local/share/uv", &["python", "tools"]),
    (".m2", &["repository"]),
    (".npm", &["_cacache"]),
    (".nuget", &["packages"]),
    (
        ".opam",
        &[
            "default/bin",
            "default/lib",
            "default/share",
            "download-cache",
        ],
    ),
    ("anaconda3", CONDA_TOOLS),
    ("go", &["bin", "pkg"]),
    ("miniconda3", CONDA_TOOLS),
];
const WHOLE_HOME_TOOLS: &[&str] = &[
    ".asdf", ".nvm", ".pyenv", ".rbenv", ".rustup", ".rvm", ".sdkman", ".volta",
];
const CONDA_TOOLS: &[&str] = &["bin", "condabin", "envs", "include", "lib", "share", "ssl"];
const BREW_TOOLS: &[&str] = &[
    "bin",
    "Cellar",
    "Frameworks",
    "Homebrew",
    "include",
    "lib",
    "libexec",
    "opt",
    "sbin",
    "share",
];
const LINUXBREW: &str = "/home/linuxbrew";
const LINK_ROOTS: &[&str] = &["/usr", "/opt", LINUXBREW, "/nix"];
const TOOL_VARIABLES: &[&str] = &[
    "CARGO_HOME",
    "CONDA_PREFIX",
    "GOMODCACHE",
    "GOPATH",
    "JAVA_HOME",
    "NVM_DIR",
    "PYENV_ROOT",
    "RUSTUP_HOME",
    "VIRTUAL_ENV",
];

struct CopySource<'a> {
    project: &'a Path,
    variable: &'a dyn Fn(&str) -> Option<OsString>,
}

struct CopyTools {
    path: OsString,
    env: Vec<(&'static str, OsString)>,
}

pub struct Sandbox {
    pub folder: PathBuf,
    /// The person's project. `folder` is another one where a Mac shows a copy of it.
    project: PathBuf,
    copied: bool,
    mounts: Vec<Mount>,
    review_masks: Option<Vec<ReviewMask>>,
    order_secrets: Option<(Arc<OrderSecrets>, bool)>,
    env: Vec<(String, String)>,
    private: system::Private,
    copy_tools: Option<CopyTools>,
    pub(crate) output: Option<Arc<OutputDir>>,
}

#[derive(Clone)]
struct ReviewMask {
    path: PathBuf,
    directory: bool,
    /// Only a Mac's rules read this: the place of a link is denied for what replaces the link.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    private_link: bool,
}

type OrderMasks = (SecretPaths, Vec<ReviewMask>, Vec<PathBuf>);

/// A place that was named with `--read`.
pub struct Place {
    real: PathBuf,
    /// Its name, where that leads over a link.
    name: Option<PathBuf>,
    /// The folders and links on the way of the name. The system knows a link by the real path of the
    /// folder it lies in.
    ways: Vec<PathBuf>,
}

impl Place {
    /// Links are followed here once, before any work begins.
    pub fn named(path: &Path) -> io::Result<Self> {
        let real = path.canonicalize()?;
        let name = std::path::absolute(path)?;
        let plain = name.components().all(|part| part != Component::ParentDir);
        let name = Some(name).filter(|name| plain && *name != real);
        let ways = name.iter().flat_map(|name| name.ancestors());
        let known = |way: &Path| Some(way.parent()?.canonicalize().ok()?.join(way.file_name()?));
        Ok(Self {
            ways: ways.filter_map(known).collect(),
            name,
            real,
        })
    }

    pub fn real(&self) -> &Path {
        &self.real
    }
}

/// A folder or file that can be seen in the box. The last one that holds a path counts.
#[derive(Clone)]
struct Mount {
    at: PathBuf,
    source: PathBuf,
    writable: bool,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    held: Arc<system::Held>,
    /// A command may read the chat's output while NUVO is still writing it.
    chat_output: bool,
    /// Only for the rules of a Mac: the ways of a `Place`.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    ways: Vec<PathBuf>,
    installed: bool,
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    home_name: Option<PathBuf>,
}

impl Mount {
    fn new(at: &Path, source: PathBuf, writable: bool) -> Result<Self, String> {
        let held = system::hold(&source)
            .map_err(|err| format!("Cannot open {}: {err}", source.display()))?;
        Ok(Self {
            at: at.into(),
            source,
            writable,
            held: Arc::new(held),
            chat_output: false,
            ways: Vec::new(),
            installed: false,
            home_name: None,
        })
    }
}

impl Sandbox {
    /// The box of an order: these files are hidden in it. Only the worker may read what a person
    /// allowed.
    pub(crate) fn hiding(
        mut self,
        secrets: Option<Arc<OrderSecrets>>,
        worker: bool,
    ) -> Result<Self, String> {
        if let Some(secrets) = &secrets {
            self.check_order_mounts(secrets)?;
        }
        self.order_secrets = secrets.map(|secrets| (secrets, worker));
        Ok(self)
    }

    fn check_order_mounts(&self, secrets: &OrderSecrets) -> Result<(), &'static str> {
        if secrets.has_files()
            && self
                .mounts
                .iter()
                .any(|mount| mount.at != mount.source && overlaps(&mount.source, &self.folder))
        {
            return Err("NUVO could not hide private files under a second mount of the project.");
        }
        Ok(())
    }

    /// The rules file of an order: what the box shows, the model could read as a whole.
    pub(crate) fn outside(path: &Path, folder: &Path, read: &[Place]) -> Result<PathBuf, String> {
        let real = system::real(path).map_err(|_| "The --emx file cannot be found.")?;
        if Self::shows(&real, folder, read) {
            return Err("Keep the --emx file outside the project, the system folders and the places given with --read.".into());
        }
        Ok(real)
    }

    /// The same for a folder and all that lies in it. One that is not there shows nothing.
    pub(crate) fn shows_part_of(path: &Path, folder: &Path, read: &[Place]) -> bool {
        system::real(path).is_ok_and(|real| {
            Self::shows(&real, folder, read)
                || read.iter().any(|place| place.real.starts_with(&real))
        })
    }

    /// Whether the commands of an order in `folder` could read what lies at this real place.
    pub(crate) fn shows(real: &Path, folder: &Path, read: &[Place]) -> bool {
        system::SYSTEM
            .iter()
            .filter_map(|place| system::real(Path::new(place)).ok())
            .chain(system::tools())
            .chain(system::real(folder))
            .chain(read.iter().map(|place| place.real.clone()))
            .any(|place| real.starts_with(place))
    }

    /// `stop` says that the time is over or a Stop came.
    pub fn new(
        folder: &Path,
        read: &[Place],
        env: Vec<(String, String)>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        Self::with_project_write(folder, read, env, stop, true, None, false)
    }

    /// The same walls, except that the project stays unchanged. `read` was resolved
    /// before the work began: a folder that leads elsewhere now is refused.
    pub fn read_only(
        folder: &Path,
        read: &[Place],
        env: Vec<(String, String)>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        Self::with_project_write(folder, read, env, stop, false, None, false)
    }

    pub(crate) fn review(
        folder: &Path,
        read: &[Place],
        env: Vec<(String, String)>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        Self::with_project_write(folder, read, env, stop, false, None, true)
    }

    pub(crate) fn bash_unavailable(&self) -> Option<&'static str> {
        self.review_masks.is_none().then_some(REVIEW_WITHOUT_BASH)
    }

    fn bash_masks(&self) -> io::Result<&[ReviewMask]> {
        self.review_masks
            .as_deref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, REVIEW_WITHOUT_BASH))
    }

    fn order_masks(&self) -> io::Result<OrderMasks> {
        let Some((secrets, worker)) = &self.order_secrets else {
            return Ok(Default::default());
        };
        // Remember replacements before looking for their other names.
        let mut private_files = secrets.snapshot()?;
        self.check_order_mounts(secrets).map_err(io::Error::other)?;
        let (masks, allowed) = secrets.masks(*worker)?;
        private_files.include(masks.iter().map(|mask| &mask.path).chain(&allowed))?;
        Ok((private_files, masks, allowed))
    }

    pub(crate) fn observe_secrets(&self, during: impl FnOnce() -> bool) -> Result<usize, String> {
        self.look_for_secrets(during, None)
    }

    /// What a command made while it could is the order's.
    pub(crate) fn observe_ended(&self, span: Span) -> Result<usize, String> {
        self.look_for_secrets(|| true, Some(span))
    }

    fn look_for_secrets(
        &self,
        during: impl FnOnce() -> bool,
        span: Option<Span>,
    ) -> Result<usize, String> {
        self.order_secrets.as_ref().map_or(Ok(0), |(secrets, _)| {
            secrets
                .observe_until(during(), span, crate::client::log)
                .map_err(|error| {
                    format!("NUVO could not check for new private files because {error}.")
                })
        })
    }

    pub(crate) fn command_names(&self) -> &[String] {
        self.order_secrets
            .as_ref()
            .filter(|(_, worker)| *worker)
            .map_or(&[], |(secrets, _)| secrets.command_names())
    }

    fn allowed_files(&self) -> &[PathBuf] {
        self.order_secrets
            .as_ref()
            .filter(|(_, worker)| *worker)
            .map_or(&[], |(secrets, _)| secrets.allowed())
    }

    pub(crate) fn secret_notice(&self) -> Option<String> {
        self.order_secrets
            .as_ref()
            .filter(|(_, worker)| *worker)
            .and_then(|(secrets, _)| secrets.notice())
    }

    pub(crate) fn order_secrets(&self) -> Option<Arc<OrderSecrets>> {
        self.order_secrets
            .as_ref()
            .map(|(secrets, _)| secrets.clone())
    }

    pub(crate) fn for_copy(
        folder: &Path,
        source: &Path,
        stop: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        Self::for_copy_with(folder, source, stop, &|name| env::var_os(name))
    }

    pub(crate) fn for_copy_with(
        folder: &Path,
        source: &Path,
        stop: &dyn Fn() -> bool,
        variable: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<Self, String> {
        if stop() {
            return Err("The copy took too long to prepare.".into());
        }
        let copy = CopySource {
            project: source,
            variable,
        };
        Self::with_project_write(folder, &[], Vec::new(), stop, true, Some(copy), false)
    }

    pub(crate) fn copy_hides(path: &Path) -> bool {
        crate::lanes::private_path(path)
            || system::HIDDEN.iter().any(|place| path.starts_with(place))
    }

    pub(crate) fn is_copy(&self) -> bool {
        self.copied
    }

    pub(crate) fn host_folder(&self) -> &Path {
        self.mount(&self.folder)
            .map_or(&self.folder, |mount| &mount.source)
    }

    /// Give the other model its own shell, private files and temporary answers. A Mac ends what
    /// runs in a box by its private place: with one for both, each would end the other's programs.
    pub(crate) fn beside(&self) -> Result<Self, String> {
        let mut mounts: Vec<_> = self
            .mounts
            .iter()
            .filter(|mount| !mount.chat_output)
            .cloned()
            .collect();
        let output = mount_output(&self.folder, self.copied, &mut mounts);
        self.with_private(mounts, output)
    }

    pub(crate) fn renew(&self) -> Result<Self, String> {
        self.with_private(self.mounts.clone(), self.output.clone())
    }

    fn with_private(
        &self,
        mounts: Vec<Mount>,
        output: Option<Arc<OutputDir>>,
    ) -> Result<Self, String> {
        let private = system::Private::new(
            &self.folder,
            &mounts,
            self.copied,
            Some(self.private.home()),
            self.review_masks.as_deref(),
        )?;
        let copy_tools = self
            .copy_tools
            .as_ref()
            .map(|tools| tools.in_home(self.private.home(), private.home()))
            .transpose()?;
        Ok(Self {
            folder: self.folder.clone(),
            project: self.project.clone(),
            copied: self.copied,
            mounts,
            review_masks: self.review_masks.clone(),
            order_secrets: self.order_secrets.clone(),
            env: self.env.clone(),
            private,
            copy_tools,
            output,
        })
    }

    fn with_project_write(
        folder: &Path,
        read: &[Place],
        env: Vec<(String, String)>,
        stop: &dyn Fn() -> bool,
        project_write: bool,
        copy: Option<CopySource<'_>>,
        review: bool,
    ) -> Result<Self, String> {
        let original = system::real(folder)
            .map_err(|err| format!("Cannot resolve the working copy: {err}"))?;
        let source = copy
            .as_ref()
            .map(|copy| system::real(copy.project))
            .transpose()
            .map_err(|err| format!("Cannot resolve the copy: {err}"))?
            .unwrap_or_else(|| original.clone());
        // A Mac's box uses the real paths. Start its shell in the copy itself.
        let folder = if cfg!(target_os = "macos") {
            source.clone()
        } else {
            original.clone()
        };
        for path in [&original, &folder] {
            if system::reserved(path)
                || system::SYSTEM
                    .iter()
                    .any(|place| overlaps(Path::new(place), path))
            {
                return Err("The working copy overlaps a system mount.".into());
            }
        }

        let mut mounts = Vec::new();
        let tools = system::tools();
        for path in system::SYSTEM.iter().map(Path::new).chain(tools.as_deref()) {
            match system::real(path) {
                Ok(place)
                    if copy.is_some()
                        && (overlaps(&place, &original) || overlaps(&place, &source)) =>
                {
                    return Err("A system mount overlaps the working copy or its storage.".into());
                }
                Ok(place) => mounts.push(Mount::new(path, place, false)?),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(format!("Cannot resolve {}: {err}", path.display())),
            }
        }
        for Place { real: path, .. } in read {
            let source = system::real(path)
                .map_err(|err| format!("Cannot resolve --read {}: {err}", path.display()))?;
            if !project_write && source != *path {
                return Err(format!(
                    "--read {} was changed by the order.",
                    path.display()
                ));
            }
            if source == folder || system::reserved(&source) {
                return Err(format!(
                    "--read {} overlaps a sandbox mount.",
                    path.display()
                ));
            }
            let info = source.metadata().map_err(|err| err.to_string())?;
            if !info.is_dir() && !info.is_file() {
                return Err(format!(
                    "--read {} must name a file or directory.",
                    path.display()
                ));
            }
            if !mounts.iter().any(|mount| mount.at == source) {
                mounts.push(Mount::new(&source.clone(), source, false)?);
            }
        }
        if copy.is_some()
            && let Some(git) = worktree_data(&original, &folder, &source)?
        {
            if [&original, &source].iter().any(|path| overlaps(path, &git))
                || system::reserved(&git)
                || Self::copy_hides(&git)
            {
                return Err("The box cannot show the working copy's Git data.".into());
            }
            mounts.push(Mount::new(&git, git.clone(), false)?);
        }
        let home = copy.as_ref().and_then(|copy| {
            (copy.variable)("HOME")
                .and_then(|path| system::real(Path::new(&path)).ok())
                .filter(|home| home.is_dir() && !system::reserved(home))
        });
        let private_home = home.as_deref().filter(|home| {
            !home.starts_with(&original)
                && !home.starts_with(&source)
                && !mounts.iter().any(|mount| home.starts_with(&mount.at))
        });
        if copy.is_some() {
            installed_tools(home.as_deref(), [&original, &source], &mut mounts);
        }
        mounts.push(Mount::new(&folder, source, project_write)?);
        // A tool that looks for the place by its name finds it too. Where the box shows a folder
        // above it, the link itself can be seen there.
        let mut names: Vec<_> = read
            .iter()
            .filter_map(|place| Some((place.name.as_deref()?, place)))
            .collect();
        names.sort_by_key(|(name, _)| name.components().count());
        for (name, place) in names {
            let shown = |mount: &Mount| name.starts_with(&mount.at) || mount.at.starts_with(name);
            if !system::reserved(name) && !mounts.iter().any(shown) {
                // It was looked at above, and `hold` follows no link.
                let mut mount = Mount::new(name, place.real.clone(), false)?;
                mount.ways.clone_from(&place.ways);
                mounts.push(mount);
            }
        }

        let review_masks = if review {
            let end = Instant::now() + REVIEW_SCAN_LIMIT;
            review_masks(&folder, MAX_REVIEW_ENTRIES, &|| {
                stop() || Instant::now() >= end
            })
            .ok()
            .filter(|masks| {
                masks.is_empty()
                    || !mounts
                        .iter()
                        .any(|mount| mount.at != mount.source && overlaps(&mount.source, &folder))
            })
        } else {
            Some(Vec::new())
        };
        if copy.is_none() && review_masks.is_some() {
            let mut fixed = BTreeSet::new();
            let git = folder.join(".git");
            match git.symlink_metadata() {
                Ok(info) if info.is_file() || info.is_dir() => protect(&git, &folder, &mut fixed)?,
                Ok(_) => return Err("The working copy's .git must be a file or directory.".into()),
                Err(err) if gone(&err) => {}
                Err(err) => return Err(format!("Cannot inspect the working copy's .git: {err}")),
            }
            projects_inside(&folder, stop, &mut fixed)?;
            for place in fixed {
                mounts.retain(|mount| !mount.at.starts_with(&place));
                mounts.push(Mount::new(&place, place.clone(), false)?);
            }
        }
        let output = mount_output(&original, copy.is_some(), &mut mounts);
        let private = system::Private::new(
            &folder,
            &mounts,
            copy.is_some(),
            private_home,
            review_masks.as_deref(),
        )?;
        let copy_tools = copy.as_ref().map(|copy| {
            CopyTools::new(
                copy.variable,
                &original,
                &folder,
                private_home.map(|home| (home, private.home())),
                &mounts,
            )
        });
        Ok(Self {
            folder,
            project: original,
            copied: copy.is_some(),
            mounts,
            review_masks,
            order_secrets: None,
            env,
            private,
            copy_tools,
            output,
        })
    }

    /// Where the commands work, when that is not the path of the project.
    pub(crate) fn elsewhere(&self) -> Option<&Path> {
        (self.folder != self.project).then_some(&self.folder)
    }

    /// What every command in the box starts with.
    fn environment(&self, command: &mut Command) {
        command
            .env_clear()
            .env("HOME", self.private.home())
            // Without it the bash of a Mac first asks the system who the person is, and waits.
            .env("SHELL", "/bin/bash")
            .env("PATH", self.programs())
            .env("TMPDIR", self.private.tmp())
            .env("TERM", "dumb")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "safe.bareRepository")
            .env("GIT_CONFIG_VALUE_0", "explicit")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat")
            .env("PAGER", "cat");
        if self.copied {
            command
                .env("GIT_OPTIONAL_LOCKS", "0")
                .env("GOCACHE", self.private.tmp().join("go-build"));
        }
        if let Some(tools) = &self.copy_tools {
            command.envs(tools.env.iter().map(|(name, value)| (*name, value)));
        }
    }

    /// The owner's guard runs outside the box. So it gets the person's own home folder, and none that
    /// the model can write to: programs load settings from there.
    pub(crate) fn guard_environment(&self, command: &mut Command) {
        let home = env::var_os("HOME")
            .and_then(|home| system::real(Path::new(&home)).ok())
            .filter(|home| !home.starts_with(&self.folder));
        command
            .env("HOME", home.unwrap_or_else(|| "/".into()))
            .env("TMPDIR", "/tmp");
    }

    /// The caller's program folders that may be read here, then the system's.
    fn programs(&self) -> std::ffi::OsString {
        if let Some(tools) = &self.copy_tools {
            return tools.path.clone();
        }
        let mut found: Vec<PathBuf> = Vec::new();
        for path in env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .filter_map(|path| system::real(&path).ok())
            // The reviewer may read the project, but the worker could have put a program there.
            .filter(|path| {
                self.mount(path)
                    .is_some_and(|mount| !mount.writable && mount.at != self.folder)
            })
            .chain(["/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from))
        {
            if !found.contains(&path) {
                found.push(path);
            }
        }
        env::join_paths(found).unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into())
    }

    fn mount(&self, path: &Path) -> Option<&Mount> {
        self.mounts
            .iter()
            .rev()
            .find(|mount| path.starts_with(&mount.at))
    }

    /// Where a file tool may read or write, with no link left in it.
    fn path(&self, path: &Path, write: bool, order_change: bool) -> Result<PathBuf, ToolError> {
        let mut path = &system::known(path);
        // The model names the files as in the project.
        let in_copy;
        if let Some(copy) = self.elsewhere()
            && !path.starts_with(copy)
            && let Ok(rest) = path.strip_prefix(&self.project)
        {
            in_copy = copy.join(rest);
            path = &in_copy;
        }
        let shown = path.display();
        // Without the path: `~` stands for the person's home, which the box does not show.
        let outside = || {
            let why = if order_change {
                "the file is outside the project and was not given with --read"
            } else {
                "this path is neither in the project nor in a place that may be read here"
            };
            ToolError::Refused(why.into())
        };
        let original = self.mount(path).ok_or_else(outside)?;
        let may_read = !write
            && self
                .allowed_files()
                .iter()
                .any(|allowed| allowed.as_os_str() == path.as_os_str());
        let allowed = |mount: &Mount, at: &Path| {
            let why = if mount.installed && system::reserved(at)
                || !mount.installed && Self::copy_hides(at) && !(may_read && path == at)
            {
                if order_change && crate::lanes::private_path(at) {
                    return Err(ToolError::Refused(files::MAY_HOLD_SECRETS.into()));
                }
                "may hold a key or a sign-in, or belongs to the system"
            } else if write && git_path(&self.folder, at) {
                "is Git's own data, which stays as it is"
            } else if write && !mount.writable {
                "was given only to read, so it stays as it is, also where the folder around it may be changed"
            } else {
                return Ok(());
            };
            let mut why = format!("`{shown}` {why}");
            if order_change && files::has_second_name(path) {
                why.push_str(&format!(", and {}", files::SECOND_NAME));
            }
            Err(ToolError::Refused(why))
        };
        allowed(original, path)?;
        if self.copied && original.at == self.folder && original.source != original.at {
            // The file tools open this without following links. Host links and absolute links
            // stored in the copy must never lead the file tools into the person's working copy.
            let rest = path.strip_prefix(&original.at).map_err(|_| outside())?;
            if rest
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
            {
                return Err(outside());
            }
            return Ok(original.source.join(rest));
        }
        let real = if path == &original.at {
            original.source.clone()
        } else {
            resolve_target(path, order_change || may_read)?
        };
        if order_change && crate::lanes::private_path(&real) {
            return Err(ToolError::Refused(files::MAY_HOLD_SECRETS.into()));
        }
        let target = self
            .mount(&real)
            .or_else(|| real.starts_with(&original.source).then_some(original))
            .ok_or_else(|| {
                if order_change && real != *path {
                    ToolError::Refused(format!(
                        "{}, through a link or a path that leads outside the project",
                        files::link_target(&real)
                    ))
                } else {
                    outside()
                }
            })?;
        // A link from a read-only mount was resolved on the host. It cannot lead back into
        // the project at a path where the box sees the copy instead.
        if self.copied && target.at == self.folder && target.source != target.at {
            return Err(outside());
        }
        allowed(target, &real)?;
        if let Some((secrets, worker)) = &self.order_secrets
            && secrets.has_files()
        {
            let info = real.symlink_metadata().ok();
            if secrets.refuses(path, &real, info.as_ref(), *worker && !write) {
                return Err(ToolError::Refused(files::MAY_HOLD_SECRETS.into()));
            }
        }
        Ok(real)
    }

    #[cfg(test)]
    pub fn read(&self, path: &Path) -> Result<File, ToolError> {
        self.read_or(path, |error| error.to_string().into())
    }

    pub(crate) fn read_or(
        &self,
        path: &Path,
        failed: impl FnOnce(io::Error) -> ToolError,
    ) -> Result<File, ToolError> {
        let real = self.path(path, false, false)?;
        let file = match files::open_real(&real, OFlags::RDONLY) {
            Ok(file) => file,
            Err(error) => return Err(failed(error)),
        };
        if let Some((secrets, worker)) = &self.order_secrets
            && secrets.has_files()
        {
            let named = system::known(path);
            let info = file.metadata().map_err(failed)?;
            if secrets.refuses(&named, &real, Some(&info), *worker) {
                return Err(ToolError::Refused(files::MAY_HOLD_SECRETS.into()));
            }
        }
        Ok(file)
    }

    pub(crate) fn skill_path(&self, path: &Path) -> Option<PathBuf> {
        self.path(path, false, false).ok()
    }

    /// A mount can show one skill without showing the folder beside it.
    pub(crate) fn skill_dirs(&self, root: &Path) -> impl Iterator<Item = PathBuf> + '_ {
        let root = system::known(root);
        self.mounts.iter().filter_map(move |mount| {
            let child = mount.at.strip_prefix(&root).ok()?.components().next()?;
            Some(root.join(child))
        })
    }

    #[cfg(test)]
    pub fn change(
        &self,
        path: &Path,
        make: impl FnOnce(Option<&str>) -> Result<String, String>,
        begin: impl FnOnce(),
    ) -> Result<(Option<String>, String), ToolError> {
        self.change_for_tool(path, |old, _| make(old), begin, false)
    }

    pub(crate) fn change_for_tool(
        &self,
        path: &Path,
        make: impl FnOnce(Option<&str>, bool) -> Result<String, String>,
        begin: impl FnOnce(),
        order: bool,
    ) -> Result<(Option<String>, String), ToolError> {
        let target = self.path(path, true, order)?;
        let check = |info: &fs::Metadata| {
            if self
                .order_secrets
                .as_ref()
                .is_some_and(|(secrets, _)| secrets.refuses(path, &target, Some(info), false))
            {
                return Err(ToolError::Refused(files::MAY_HOLD_SECRETS.into()));
            }
            Ok(())
        };
        if order && files::has_second_name(&target) {
            let known = system::known(path);
            let relative = known
                .strip_prefix(&self.folder)
                .or_else(|_| known.strip_prefix(&self.project))
                .map_err(|_| ToolError::Refused("the file is outside the project".into()))?;
            #[cfg(target_os = "linux")]
            let held = &*self
                .mount(&self.folder)
                .ok_or("The project is unavailable.")?
                .held;
            #[cfg(target_os = "macos")]
            let held = files::folder(self.host_folder()).map_err(|error| error.to_string())?;
            return files::linked::change(held, relative, check, |old| make(old, false), begin);
        }
        let mut file = match files::open_real(&target, OFlags::RDWR) {
            Ok(file) => Some(file),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(crate::disk::words(&err).into()),
        };
        let mut old = None;
        if let Some(file) = &mut file {
            if self
                .order_secrets
                .as_ref()
                .is_some_and(|(secrets, _)| secrets.has_files())
            {
                check(&file.metadata().map_err(|error| error.to_string())?)?;
            }
            old = Some(files::text(file)?);
        }
        let new = make(old.as_deref(), true)?;
        begin();
        let create = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL;
        file.map_or_else(|| files::open_real(&target, create), Ok)
            .and_then(|file| files::replace(file, old.as_deref(), &new))
            .map_err(|err| crate::disk::words(&err))?;
        Ok((old, new))
    }
}

#[cfg(test)]
mod copy_tests {
    use super::*;
    use std::{
        cell::Cell,
        os::unix::fs::{PermissionsExt, symlink},
    };

    pub(super) fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let top = temp.path().canonicalize().unwrap();
        let (home, project, copy) = (top.join("home"), top.join("home/project"), top.join("copy"));
        fs::create_dir_all(&project).unwrap();
        fs::create_dir(&copy).unwrap();
        (temp, home, project, copy)
    }

    pub(super) fn prepare(home: &Path, project: &Path, copy: &Path) -> Sandbox {
        Sandbox::for_copy_with(project, copy, &|| false, &|name| {
            (name == "HOME").then(|| home.as_os_str().to_owned())
        })
        .unwrap()
    }

    #[test]
    fn preparing_a_copy_does_not_walk_the_registry() {
        let (_temp, home, project, copy) = fixture();
        let registry = home.join(".cargo/registry");
        let package = registry.join("src/package/credentials");
        let unreadable = registry.join("unreadable");
        for dir in [&package, &unreadable] {
            fs::create_dir_all(dir).unwrap();
        }
        for number in 0..20_000 {
            fs::write(package.join(number.to_string()), []).unwrap();
        }
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        let checks = Cell::new(0);
        let stop = || {
            checks.set(checks.get() + 1);
            checks.get() > 200
        };
        let sandbox = Sandbox::for_copy_with(&project, &copy, &stop, &|name| {
            (name == "HOME").then(|| home.clone().into())
        });
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o700)).unwrap();
        let sandbox = sandbox.unwrap();
        assert!(sandbox.read(&package.join("0")).is_ok());
    }

    #[test]
    fn the_copy_finds_the_programs_of_the_person() {
        let (_temp, home, project, copy) = fixture();
        let bin = home.join(".cargo/bin");
        let tools = home.join(".rustup/bin");
        for path in [&home.join(".cargo"), &tools] {
            fs::create_dir_all(path).unwrap();
        }
        symlink(&tools, &bin).unwrap();
        fs::write(tools.join("fixture"), "").unwrap();
        let sandbox = Sandbox::for_copy_with(&project, &copy, &|| false, &|name| match name {
            "HOME" => Some(home.clone().into()),
            "PATH" => Some(bin.clone().into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            sandbox.programs(),
            sandbox.private.home().join(".cargo/bin").into_os_string()
        );
        assert!(sandbox.read(&bin.join("fixture")).is_ok());
    }

    #[test]
    fn no_private_file_of_the_home_can_be_seen() {
        let (temp, home, project, staged) = fixture();
        let registry = home.join(".cargo/registry");
        let outside = temp.path().canonicalize().unwrap().join("outside");
        let names = [
            ".ssh",
            ".netrc",
            ".aws",
            ".cargo/credentials.toml",
            ".gem/credentials",
            ".npmrc",
            ".config",
        ];
        for name in names {
            let path = home.join(name);
            let file = if [".ssh", ".aws", ".config"].contains(&name) {
                path.join("fixture")
            } else {
                path
            };
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "fixture").unwrap();
        }
        for dir in [&registry, &home.join(".gem/ruby")] {
            fs::create_dir_all(dir).unwrap();
        }
        let sandbox = prepare(&home, &project, &staged);
        for name in names {
            let path = home.join(name);
            let target = outside.join(name);
            assert!(sandbox.read(&path).is_err(), "{name}");
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::rename(&path, &target).unwrap();
            symlink(&target, &path).unwrap();
            symlink(&path, registry.join(name.replace('/', "-"))).unwrap();
        }
        for (name, target) in [
            (".deno/bin", &outside),
            (".pyenv", &home),
            (".nvm", &project),
            (".rbenv", &staged),
        ] {
            let path = home.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            symlink(target, &path).unwrap();
        }
        let sandbox = prepare(&home, &project, &staged);
        for name in names {
            for path in [
                home.join(name),
                outside.join(name),
                registry.join(name.replace('/', "-")),
            ] {
                assert!(sandbox.read(&path).is_err(), "{path:?}");
            }
        }
        for name in [".deno/bin", ".pyenv", ".nvm", ".rbenv"] {
            assert!(sandbox.mount(&home.join(name)).is_none(), "{name}");
        }
    }

    #[test]
    fn the_box_of_an_order_is_as_before() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        fs::create_dir_all(project.join(".git")).unwrap();
        let project = project.canonicalize().unwrap();
        for sandbox in [
            Sandbox::new(&project, &[], Vec::new(), &|| false).unwrap(),
            Sandbox::read_only(&project, &[], Vec::new(), &|| false).unwrap(),
        ] {
            assert!(sandbox.copy_tools.is_none());
            assert!(sandbox.mounts.iter().all(|mount| !mount.installed));
            assert!(!sandbox.mount(&project.join(".git")).unwrap().writable);
            let mut command = Command::new("/bin/bash");
            sandbox.environment(&mut command);
            assert!(!command.get_envs().any(|(key, _)| key == "GOCACHE"));
        }
    }
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

pub(crate) fn directory_entries(path: &Path) -> io::Result<(std::os::fd::OwnedFd, Dir)> {
    let held = files::folder(path)?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = openat(&held, ".", flags, Mode::empty())?;
    let entries = Dir::read_from(&fd)?;
    Ok((fd, entries))
}

fn review_masks(
    folder: &Path,
    remaining: usize,
    stop: &dyn Fn() -> bool,
) -> io::Result<Vec<ReviewMask>> {
    let mut masks = Vec::new();
    walk_project(folder, remaining, stop, |fd, name, path, kind, covered| {
        let directory = kind == FileType::Directory;
        let hidden = Sandbox::copy_hides(&path);
        if hidden
            && kind == FileType::RegularFile
            && statat(fd, name, AtFlags::SYMLINK_NOFOLLOW)?.st_nlink > 1
        {
            // A path mask does not cover other names of the same file.
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mask = hidden && !covered && (!directory || hides_folder(&path));
        if mask {
            if kind == FileType::Symlink || cfg!(target_os = "macos") && path.to_str().is_none() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            masks.push(ReviewMask {
                path,
                directory,
                private_link: false,
            });
        }
        Ok(covered || mask)
    })?;
    Ok(masks)
}

fn hides_folder(path: &Path) -> bool {
    // The plain credentials directory can contain public source files.
    Sandbox::copy_hides(&path.join("file.rs"))
}

fn walk_project(
    folder: &Path,
    mut remaining: usize,
    stop: &dyn Fn() -> bool,
    mut visit: impl FnMut(&std::os::fd::OwnedFd, &OsStr, PathBuf, FileType, bool) -> io::Result<bool>,
) -> io::Result<()> {
    let mut open = vec![(folder.to_owned(), false)];
    while let Some((place, covered)) = open.pop() {
        if stop() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let (fd, entries) = directory_entries(&place)?;
        for entry in entries {
            if stop() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let entry = entry?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if matches!(name.as_bytes(), b"." | b"..") {
                continue;
            }
            remaining = remaining
                .checked_sub(1)
                .ok_or_else(|| io::Error::other("the project has too many entries"))?;
            let mut kind = entry.file_type();
            if kind == FileType::Unknown {
                kind =
                    FileType::from_raw_mode(statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode);
            }
            let path = place.join(name);
            let next = visit(&fd, name, path.clone(), kind, covered)?;
            if kind == FileType::Directory {
                open.push((path, next));
            }
        }
    }
    if stop() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

fn mount_output(project: &Path, copied: bool, mounts: &mut Vec<Mount>) -> Option<Arc<OutputDir>> {
    let output = OutputDir::new(project, |path| {
        !system::reserved(path)
            && (!copied
                || !mounts
                    .iter()
                    .any(|mount| overlaps(path, &mount.at) || overlaps(path, &mount.source)))
    })
    .ok()
    .filter(|output| {
        let path = output.path();
        Mount::new(path, path.to_owned(), false).is_ok_and(|mut mount| {
            mount.chat_output = true;
            mounts.push(mount);
            true
        })
    });
    mounts.sort_by_key(|mount| mount.at.components().count());
    output.map(Arc::new)
}

fn installed_tools(home: Option<&Path>, projects: [&Path; 2], mounts: &mut Vec<Mount>) {
    let brew = BREW_TOOLS
        .iter()
        .map(|name| (Path::new(LINUXBREW).join(".linuxbrew").join(name), None));
    let user = home.into_iter().flat_map(|home| {
        WHOLE_HOME_TOOLS
            .iter()
            .map(PathBuf::from)
            .chain(HOME_TOOLS.iter().flat_map(|(root, children)| {
                children.iter().map(move |name| Path::new(root).join(name))
            }))
            .map(move |name| (home.join(&name), Some(name)))
    });
    let places: Vec<_> = brew.chain(user).collect();
    let safe = |path: &Path| {
        !system::reserved(path)
            && !projects.iter().any(|project| overlaps(path, project))
            && !home.is_some_and(|home| home.starts_with(path))
    };
    let listed = |real: &Path| {
        places.iter().any(|(path, _)| real.starts_with(path))
            || (!home.is_some_and(|home| real.starts_with(home))
                && LINK_ROOTS.iter().any(|root| real.starts_with(root)))
    };
    for (at, home_name) in &places {
        let Ok(real) = system::real(at) else {
            continue;
        };
        if !safe(at)
            || !safe(&real)
            || !listed(&real)
            || !real
                .metadata()
                .is_ok_and(|info| info.is_dir() || info.is_file())
        {
            continue;
        }
        let covered = mounts
            .iter()
            .any(|mount| mount.at == mount.source && real.starts_with(&mount.at));
        if covered && *at == real && home_name.is_none() {
            continue;
        }
        let Ok(mut mount) = Mount::new(at, real.clone(), false) else {
            continue;
        };
        mount.installed = true;
        mount.home_name.clone_from(home_name);
        if *at != real {
            // Absolute links and PATH can use the resolved name of the installation.
            if !covered {
                let Ok(mut physical) = Mount::new(&real, real.clone(), false) else {
                    continue;
                };
                physical.installed = true;
                mounts.push(physical);
            }
            if let Ok(place) = Place::named(at) {
                mount.ways = place.ways;
            }
        }
        mounts.push(mount);
    }
}

impl CopyTools {
    fn in_home(&self, old: &Path, new: &Path) -> Result<Self, String> {
        let rebase = |path: PathBuf| match path.strip_prefix(old) {
            Ok(relative) => new.join(relative),
            Err(_) => path,
        };
        let list = |value: &OsStr| {
            env::join_paths(env::split_paths(value).map(rebase))
                .map_err(|error| format!("Cannot set the shell's program folders: {error}"))
        };
        let mut vars = Vec::new();
        for &(name, ref value) in &self.env {
            let value = if name == "GOPATH" {
                list(value)?
            } else {
                rebase(value.into()).into_os_string()
            };
            vars.push((name, value));
        }
        Ok(Self {
            path: list(&self.path)?,
            env: vars,
        })
    }

    fn new(
        variable: &dyn Fn(&str) -> Option<OsString>,
        original: &Path,
        folder: &Path,
        home: Option<(&Path, &Path)>,
        mounts: &[Mount],
    ) -> Self {
        let visible = |path: &Path| {
            if !path.is_absolute() {
                return None;
            }
            if let Some((host, own)) = home
                && let Ok(relative) = path.strip_prefix(host)
                && (path == host
                    || mounts.iter().any(|mount| {
                        mount.home_name.is_some()
                            && mount.at.starts_with(path)
                            && (mount.at != path || mount.source.is_dir())
                    }))
            {
                return Some(own.join(relative));
            }
            let real = system::real(path).ok()?;
            if !real.is_dir() || system::reserved(&real) {
                return None;
            }
            if let Ok(relative) = real.strip_prefix(original) {
                let project = mounts.iter().find(|mount| mount.at == folder)?;
                return project
                    .source
                    .join(relative)
                    .is_dir()
                    .then(|| folder.join(relative));
            }
            mounts
                .iter()
                .any(|mount| real.starts_with(&mount.source))
                .then_some(real)
        };
        let paths = variable("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
        let path_list = |value: &OsStr| {
            env::join_paths(env::split_paths(value).filter_map(|path| visible(&path)))
                .unwrap_or_default()
        };
        let path = path_list(&paths);
        let env = TOOL_VARIABLES
            .iter()
            .filter_map(|&name| {
                let value = variable(name)?;
                let value = if name == "GOPATH" {
                    path_list(&value)
                } else {
                    visible(Path::new(&value))?.into_os_string()
                };
                (!value.is_empty()).then_some((name, value))
            })
            .collect();
        Self { path, env }
    }
}

/// A linked worktree needs its admin directory and the Git data shared with the main worktree.
/// The backlink and layout must agree before a file in the project can add a host mount.
fn worktree_data(original: &Path, folder: &Path, source: &Path) -> Result<Option<PathBuf>, String> {
    let git = source.join(".git");
    let unavailable = || "The box cannot show the working copy's Git data.".to_owned();
    match git.symlink_metadata() {
        Ok(info) if info.is_dir() => return Ok(None),
        Ok(info) if info.is_file() => {}
        Err(error) if gone(&error) => return Ok(None),
        _ => return Err(unavailable()),
    }
    let target = git_name(&git, b"gitdir: ")?.ok_or_else(unavailable)?;
    let data = system::real(&original.join(&target)).map_err(|_| unavailable())?;
    if data.starts_with(original) {
        if folder != original && target.is_absolute() {
            return Err(unavailable());
        }
        return Ok(None);
    }
    if folder != original && !target.is_absolute() {
        return Err(unavailable());
    }
    let common = named(&data.join("commondir"), b"")?.ok_or_else(unavailable)?;
    if data.parent() != Some(common.join("worktrees").as_path())
        || named(&data.join("gitdir"), b"")?.as_deref() != Some(&original.join(".git"))
        || !git_data(&common)
    {
        return Err(unavailable());
    }
    Ok(Some(common))
}

/// What a command must not change in the working copy: the git data of projects inside it, such as
/// submodules, whose settings and hooks start programs later, outside the box, just as those of
/// the working copy itself; and folders nobody can look into, as such data may lie there.
fn projects_inside(
    folder: &Path,
    stop: &dyn Fn() -> bool,
    fixed: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    let mut open = vec![folder.to_owned()];
    let too_long = || "The working copy could not be looked through in time.".to_owned();
    while let Some(place) = open.pop() {
        if stop() {
            return Err(too_long());
        }
        few(fixed)?;
        let mut inside = Vec::new();
        let mut parts = 0;
        let entries = match fs::read_dir(&place) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied && place != folder => {
                fixed.insert(place);
                continue;
            }
            Err(error) if gone(&error) => continue,
            Err(error) => return Err(unseen(&place, &error)),
        };
        for entry in entries {
            if stop() {
                return Err(too_long());
            }
            let entry = entry.map_err(|error| unseen(&place, &error))?;
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) if gone(&error) => continue,
                Err(error) => return Err(unseen(&entry.path(), &error)),
            };
            let name = entry.file_name();
            parts += usize::from(["HEAD", "objects", "refs"].iter().any(|part| name == *part));
            if name.eq_ignore_ascii_case(".git") {
                if place != folder {
                    protect(&entry.path(), folder, fixed)?;
                }
            } else if kind.is_dir() {
                inside.push(entry.path());
            }
        }
        // Git data without a working copy of its own, such as a mirror.
        if parts < 3 || !git_data(&place) {
            open.extend(inside);
        } else if place == folder {
            return Err(
                "This folder is git data itself. Start the order in a working copy of it.".into(),
            );
        } else {
            keep(&place, folder, &place, fixed)?;
        }
    }
    few(fixed)
}

fn few(fixed: &BTreeSet<PathBuf>) -> Result<(), String> {
    if fixed.len() > MAX_PROJECTS {
        return Err(format!(
            "The working copy holds more than {MAX_PROJECTS} other projects. Choose a smaller folder."
        ));
    }
    Ok(())
}

/// Whether git takes this folder for its data. One that cannot be looked into counts as such.
fn git_data(place: &Path) -> bool {
    let folder = |name| match fs::metadata(place.join(name)) {
        Ok(info) => info.is_dir(),
        Err(error) => !gone(&error),
    };
    let head = place.join("HEAD");
    let mut start = Vec::new();
    let read = files::open_agreed(&head, OFlags::RDONLY, Mode::empty())
        .and_then(|head| head.take(40).read_to_end(&mut start));
    let names = match read {
        Ok(_) => {
            start.starts_with(b"ref:")
                || start.len() == 40 && start.iter().all(u8::is_ascii_hexdigit)
        }
        Err(error) => head.is_symlink() || error.kind() == io::ErrorKind::PermissionDenied,
    };
    names && folder("objects") && folder("refs")
}

fn gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

fn unseen(path: &Path, error: &io::Error) -> String {
    format!("Cannot look through {}: {error}", path.display())
}

/// Keep a `.git` as it is, and what it leads to as far as that lies in the working copy: as a
/// file it names the folder with the data, which may share those of another.
fn protect(git: &Path, folder: &Path, fixed: &mut BTreeSet<PathBuf>) -> Result<(), String> {
    let info = git
        .symlink_metadata()
        .map_err(|error| unseen(git, &error))?;
    if !info.is_file() && !info.is_dir() {
        return Err(format!(
            "{} is no file or folder of its own, so it cannot be protected. Choose a smaller folder.",
            git.display()
        ));
    }
    let data = if info.is_file() {
        named(git, b"gitdir: ")?
    } else {
        Some(git.to_owned())
    };
    let shared = match &data {
        Some(data) if access(data, Access::EXEC_OK).is_ok() => named(&data.join("commondir"), b"")?,
        _ => None,
    };
    for place in [Some(git.to_owned()), shared, data].into_iter().flatten() {
        keep(&place, folder, git.parent().unwrap_or(git), fixed)?;
    }
    Ok(())
}

/// Keep git data as it is, with what the links in it lead to, as far as that lies in the working
/// copy.
fn keep(
    place: &Path,
    folder: &Path,
    owner: &Path,
    fixed: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    // In these a link can stand for a single file, such as a hook.
    let mut links = Vec::new();
    for inside in ["", "hooks", "info", "objects", "refs"] {
        let inside = place.join(inside);
        match fs::read_dir(&inside) {
            Ok(entries) => links.extend(entries.flatten().map(|entry| entry.path())),
            // Git goes through a folder that it cannot list, and starts a hook in it.
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    && access(place, Access::EXEC_OK).is_ok() =>
            {
                return Err(unseen(&inside, &error));
            }
            Err(_) => {}
        }
    }
    let targets = links
        .iter()
        .filter(|path| path.is_symlink())
        .filter_map(|path| system::real(path).ok());
    for place in [place.to_owned()].into_iter().chain(targets) {
        if folder.starts_with(&place) {
            return Err(format!(
                "This folder holds the git data of {}. Start the order there.",
                owner.display()
            ));
        }
        if place.starts_with(folder) && !fixed.iter().any(|known| place.starts_with(known)) {
            fixed.insert(place);
        }
    }
    Ok(())
}

/// The folder that a small file of git names behind `start`, seen from where that file is.
fn named(file: &Path, start: &[u8]) -> Result<Option<PathBuf>, String> {
    let Some(name) = git_name(file, start)?.and_then(|name| Some(file.parent()?.join(name))) else {
        return Ok(None);
    };
    match system::real(&name) {
        Ok(place) => Ok(Some(place)),
        // Nothing is there, or nobody can look: then a folder on the way is kept as it is.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::NotADirectory
                    | io::ErrorKind::PermissionDenied
            ) =>
        {
            Ok(None)
        }
        // A name that git may read in another way.
        Err(error) => Err(unseen(file, &error)),
    }
}

fn git_name(file: &Path, start: &[u8]) -> Result<Option<PathBuf>, String> {
    let mut text = Vec::new();
    match files::open_agreed(file, OFlags::RDONLY, Mode::empty())
        .and_then(|file| file.take(16 * 1024).read_to_end(&mut text))
    {
        Ok(_) => {}
        Err(error) if gone(&error) => return Ok(None),
        Err(error) => return Err(unseen(file, &error)),
    }
    while text.pop_if(|last| matches!(last, b'\n' | b'\r')).is_some() {}
    Ok(text
        .strip_prefix(start)
        .filter(|name| !name.is_empty())
        .map(|name| PathBuf::from(OsStr::from_bytes(name))))
}

fn git_path(folder: &Path, path: &Path) -> bool {
    path.strip_prefix(folder).is_ok_and(files::git_path)
}

// Preserve the suffix for new files. A missing path cannot resolve a parent
// step, and the descriptor-based open below rejects any links in that suffix.
fn resolve_target(path: &Path, order_change: bool) -> Result<PathBuf, ToolError> {
    for parent in path.ancestors() {
        // On a Mac the descriptor may report another name for the same inode.
        let real = if cfg!(target_os = "macos") && order_change && files::has_second_name(parent) {
            parent.canonicalize()
        } else {
            system::real(parent)
        };
        match real {
            Ok(real) => {
                let rest = path.strip_prefix(parent).map_err(|_| no_way(path))?;
                if rest
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)))
                {
                    return Err(no_way(path));
                }
                return Ok(if order_change && rest.as_os_str().is_empty() {
                    real
                } else {
                    real.join(rest)
                });
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.to_string().into()),
        }
    }
    Err(no_way(path))
}

fn no_way(path: &Path) -> ToolError {
    ToolError::Refused(format!(
        "`{}` goes back with `..` from a folder that does not exist",
        path.display()
    ))
}

#[cfg(test)]
#[test]
fn emx_file_must_be_outside_every_visible_place() {
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let file = outside.path().join("rules");
    fs::write(&file, "rules").unwrap();
    let real = system::real(&file).unwrap();
    let check = |path: &Path, read: &[PathBuf]| {
        let read: Vec<_> = read
            .iter()
            .map(|path| Place::named(path).unwrap())
            .collect();
        Sandbox::outside(path, project.path(), &read)
    };
    assert_eq!(check(&file, &[]).unwrap(), real);
    assert!(check(&file, &[system::real(outside.path()).unwrap()]).is_err());
    let inside = project.path().join("rules");
    fs::write(&inside, "rules").unwrap();
    let link = outside.path().join("link");
    std::os::unix::fs::symlink(&inside, &link).unwrap();
    assert!(check(&inside, &[]).is_err() && check(&link, &[]).is_err());
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn the_file_tools_do_not_show_what_the_box_hides() {
    let temp = tempfile::tempdir().unwrap();
    let sandbox = Sandbox::new(temp.path(), &[], Vec::new(), &|| false).unwrap();
    for place in system::HIDDEN {
        let said = sandbox.read(&Path::new(place).join("log/no such file.log"));
        assert!(matches!(said, Err(ToolError::Refused(_))), "{place}");
    }
}

#[test]
fn a_review_scan_covers_private_paths_without_following_links() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let folder = temp.path().canonicalize().unwrap();
    for name in [".private", "credentials", ".git"] {
        fs::create_dir(folder.join(name)).unwrap();
    }
    for name in [
        ".env",
        ".private/notes",
        "credentials/mod.rs",
        "credentials/data.json",
        ".git/.env",
    ] {
        fs::write(folder.join(name), []).unwrap();
    }
    symlink("..", folder.join("outside")).unwrap();
    symlink(".", folder.join("loop")).unwrap();
    let masks = review_masks(&folder, 10, &|| false).unwrap();
    let actual: BTreeSet<_> = masks
        .iter()
        .map(|mask| (mask.path.strip_prefix(&folder).unwrap(), mask.directory))
        .collect();
    assert_eq!(
        actual,
        BTreeSet::from([
            (Path::new(".env"), false),
            (Path::new(".git/.env"), false),
            (Path::new(".private"), true),
            (Path::new("credentials/data.json"), false),
        ])
    );
    assert!(review_masks(&folder, 9, &|| false).is_err());
    assert!(review_masks(&folder, 10, &|| true).is_err());

    fs::hard_link(folder.join(".private/notes"), folder.join("second-name")).unwrap();
    assert!(review_masks(&folder, 11, &|| false).is_err());
    fs::remove_file(folder.join("second-name")).unwrap();
    symlink("credentials/mod.rs", folder.join(".env.local")).unwrap();
    assert!(review_masks(&folder, 11, &|| false).is_err());
}

#[cfg(test)]
mod order_change_tests {
    use super::*;

    #[test]
    fn an_order_names_why_the_sandbox_refuses_a_file() {
        use std::os::unix::fs::symlink;

        let (temp, _, project, _) = copy_tests::fixture();
        let outside = temp.path().join("other");
        let private = project.join(".env");
        fs::write(&outside, "before").unwrap();
        fs::write(&private, "private fixture").unwrap();
        symlink(&outside, project.join("outside-link")).unwrap();
        symlink(".env", project.join("private-link")).unwrap();
        fs::create_dir(project.join(".git")).unwrap();
        fs::hard_link(&outside, project.join(".git/config")).unwrap();
        let sandbox = Sandbox::new(&project, &[], Vec::new(), &|| false).unwrap();
        for (path, reason) in [
            (outside.clone(), "outside the project"),
            (project.join("outside-link"), "this is the file"),
            (private.clone(), "it may hold secrets"),
            (project.join("private-link"), "it may hold secrets"),
            (project.join(".git/config"), "this file has a second name"),
        ] {
            let result =
                sandbox.change_for_tool(&path, |_, _| panic!("opened {path:?}"), || {}, true);
            let Err(ToolError::Refused(why)) = result else {
                panic!("{path:?}: {result:?}");
            };
            assert!(why.contains(reason), "{path:?}: {why}");
            assert!(!why.contains("private fixture"));
        }
        assert_eq!(fs::read(outside).unwrap(), b"before");
        assert_eq!(fs::read(private).unwrap(), b"private fixture");
    }

    #[test]
    fn an_order_replaces_an_executable_with_a_second_name() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        let (temp, _, project, _) = copy_tests::fixture();
        let path = project.join("run");
        let other = temp.path().join("other");
        fs::write(&other, "before").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o751)).unwrap();
        fs::hard_link(&other, &path).unwrap();
        let alias = project.join("alias");
        symlink("run", &alias).unwrap();
        let sandbox = Sandbox::new(&project, &[], Vec::new(), &|| false).unwrap();
        let result = sandbox.change_for_tool(&alias, |_, _| panic!("followed a link"), || {}, true);
        assert!(matches!(result, Err(ToolError::Refused(why)) if why.contains("link")));
        sandbox
            .change_for_tool(&path, |_, _| Ok("after".into()), || {}, true)
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"after");
        assert_eq!(fs::read(&other).unwrap(), b"before");
        let (new, old) = (fs::metadata(&path).unwrap(), fs::metadata(&other).unwrap());
        assert_eq!(new.mode() & 0o7777, 0o751);
        assert_eq!(old.mode() & 0o7777, 0o751);
        assert_eq!((new.uid(), new.gid()), (old.uid(), old.gid()));
    }

    #[test]
    fn an_order_leaves_a_replacement_made_during_the_edit() {
        let (temp, _, project, _) = copy_tests::fixture();
        let path = project.join("file");
        let other = temp.path().join("other");
        let replacement = temp.path().join("replacement");
        fs::write(&other, "before").unwrap();
        fs::hard_link(&other, &path).unwrap();
        fs::write(&replacement, "replacement").unwrap();
        let sandbox = Sandbox::new(&project, &[], Vec::new(), &|| false).unwrap();
        let result = sandbox.change_for_tool(
            &path,
            |_, _| Ok("after".into()),
            || {
                assert_eq!(fs::read_dir(&project).unwrap().count(), 2);
                fs::rename(&replacement, &path).unwrap();
            },
            true,
        );
        assert!(matches!(result, Err(ToolError::Failed(why)) if why.contains("file changed")));
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        assert_eq!(fs::read(&other).unwrap(), b"before");
        assert_eq!(fs::read_dir(&project).unwrap().count(), 1);
    }

    #[test]
    fn an_order_refuses_to_replace_a_hard_link_with_an_attribute() {
        use rustix::fs::{XattrFlags, fsetxattr};

        let (temp, _, project, _) = copy_tests::fixture();
        let path = project.join("file");
        let other = temp.path().join("other");
        fs::write(&other, "before").unwrap();
        fs::hard_link(&other, &path).unwrap();
        let file = File::open(&other).unwrap();
        let attribute = fsetxattr(&file, "user.fixture", b"example", XattrFlags::empty());
        if matches!(attribute, Err(rustix::io::Errno::NOTSUP)) {
            return;
        }
        attribute.unwrap();
        let sandbox = Sandbox::new(&project, &[], Vec::new(), &|| false).unwrap();
        let result =
            sandbox.change_for_tool(&path, |_, _| panic!("read a protected file"), || {}, true);
        assert!(
            matches!(result, Err(ToolError::Refused(why)) if why.contains("second name") && why.contains("extended attributes"))
        );
        assert_eq!(fs::read(&path).unwrap(), b"before");
        assert_eq!(fs::read(&other).unwrap(), b"before");
        assert_eq!(fs::read_dir(&project).unwrap().count(), 1);
    }
}

#[cfg(test)]
mod order_secret_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn project() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        fs::write(folder.join(".env"), "brindlewort").unwrap();
        (temp, folder)
    }

    fn scan(
        folder: &Path,
        allowed: &[PathBuf],
        stop: &dyn Fn() -> bool,
    ) -> Result<OrderSecrets, String> {
        OrderSecrets::scan(
            folder,
            allowed,
            Instant::now() + Duration::from_secs(30),
            stop,
        )
    }

    #[test]
    fn may_read_rejects_each_invalid_path() {
        let (_temp, folder) = project();
        fs::create_dir(folder.join(".private")).unwrap();
        fs::write(folder.join(".private/inside"), []).unwrap();
        fs::write(folder.join("plain"), []).unwrap();
        symlink(".private", folder.join("through")).unwrap();
        symlink(".env", folder.join(".env.link")).unwrap();
        for (name, reason) in [
            ("", "empty"),
            ("/.env", "relative"),
            (".private/../.env", ".."),
            (".env.missing", "exist"),
            (".private", "file"),
            (".env.link", "link"),
            ("through/inside", "link"),
            ("plain", "already"),
        ] {
            let result = scan(&folder, &[name.into()], &|| false);
            assert!(result.err().unwrap().contains(reason), "{name:?}");
        }
    }

    #[test]
    fn order_scan_stops_on_time_and_keeps_an_empty_project_quiet() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        assert!(scan(&folder, &[], &|| true).is_err());
        let secrets = scan(&folder, &[], &|| false).unwrap();
        assert!(secrets.notice().is_none());
        assert!(secrets.hidden().is_empty() && secrets.result_lines(&[]).is_empty());
        assert!(secrets.allowed().is_empty());
        assert!(secrets.masks(true).unwrap().0.is_empty());
    }

    #[test]
    fn order_begins_with_private_files_whose_other_name_is_outside_the_project() {
        let (_temp, folder) = project();
        let outside = tempfile::tempdir().unwrap();
        let other = outside.path().join("outside");
        fs::hard_link(folder.join(".env"), &other).unwrap();
        symlink(&other, folder.join(".env.link")).unwrap();
        symlink("nowhere", folder.join(".env.empty")).unwrap();
        let secrets = scan(&folder, &[], &|| false).unwrap();
        // The store of a package manager drops its name while the order runs.
        fs::remove_file(other).unwrap();
        #[cfg(target_os = "macos")]
        assert_eq!(
            hides(&secrets, &folder),
            [".env", ".env.empty", ".env.link"]
        );
        #[cfg(target_os = "linux")]
        assert_eq!(hides(&secrets, &folder), [".env"]);
    }

    fn names(folder: &Path, paths: impl IntoIterator<Item = PathBuf>) -> Vec<String> {
        let name = |path: PathBuf| path.strip_prefix(folder).unwrap().display().to_string();
        paths.into_iter().map(name).collect()
    }

    fn hides(secrets: &OrderSecrets, folder: &Path) -> Vec<String> {
        let masks = secrets.masks(true).unwrap().0;
        names(folder, masks.into_iter().map(|mask| mask.path))
    }

    #[test]
    fn a_private_file_saved_anew_by_a_person_stays_hidden_or_allowed() {
        let (_temp, folder) = project();
        fs::write(folder.join(".env.more"), "brindlewort").unwrap();
        fs::write(folder.join(".env.gone"), "brindlewort").unwrap();
        let secrets = scan(&folder, &[".env".into()], &|| false).unwrap();
        for name in [".env", ".env.more"] {
            fs::write(folder.join("new"), "velderleaf").unwrap();
            fs::rename(folder.join("new"), folder.join(name)).unwrap();
        }
        fs::remove_file(folder.join(".env.gone")).unwrap();
        #[cfg(target_os = "macos")]
        assert_eq!(hides(&secrets, &folder), [".env.gone", ".env.more"]);
        #[cfg(target_os = "linux")]
        assert_eq!(hides(&secrets, &folder), [".env.more"]);
        assert_eq!(names(&folder, secrets.masks(true).unwrap().1), [".env"]);
        assert_eq!(
            secrets.masks(false).unwrap().0.len(),
            2 + usize::from(cfg!(target_os = "macos"))
        );
        assert!(secrets.masks(false).unwrap().1.is_empty());
    }

    /// A disk gives the number of a deleted file to the next new one. Here a rename does the same:
    /// what was `.env` is found at the place of the other private file.
    #[test]
    fn a_private_file_stays_hidden_when_another_one_has_its_number() {
        let (_temp, folder) = project();
        fs::write(folder.join(".env.more"), "brindlewort").unwrap();
        let hidden = scan(&folder, &[], &|| false).unwrap();
        let secrets = scan(&folder, &[".env".into()], &|| false).unwrap();
        fs::rename(folder.join(".env"), folder.join(".env.more")).unwrap();
        fs::write(folder.join(".env"), "velderleaf").unwrap();
        assert_eq!(hides(&hidden, &folder), [".env", ".env.more"]);
        assert_eq!(hides(&secrets, &folder), [".env.more"]);
        assert_eq!(names(&folder, secrets.masks(true).unwrap().1), [".env"]);
        // The allowed file is gone, and only its number is still there.
        fs::remove_file(folder.join(".env")).unwrap();
        assert_eq!(hides(&secrets, &folder), [".env.more"]);
        assert!(secrets.masks(true).unwrap().1.is_empty());
    }

    #[test]
    fn an_allowed_file_stays_allowed_when_its_folder_gets_another_name() {
        let (_temp, folder) = project();
        fs::create_dir(folder.join("before")).unwrap();
        fs::write(folder.join("before/.env"), "velderleaf").unwrap();
        fs::hard_link(folder.join("before/.env"), folder.join("alias")).unwrap();
        let secrets = scan(&folder, &["before/.env".into()], &|| false).unwrap();
        assert_eq!(hides(&secrets, &folder), [".env", "alias"]);
        fs::rename(folder.join("before"), folder.join("after")).unwrap();
        assert_eq!(hides(&secrets, &folder), [".env"]);
        let shown = names(&folder, secrets.masks(true).unwrap().1);
        assert_eq!(shown, ["after/.env", "alias"]);
    }

    #[test]
    fn order_notice_lists_at_most_five_hidden_names_and_the_result_explains_access() {
        let (_temp, folder) = project();
        for index in 0..6 {
            fs::write(folder.join(format!(".env.{index}")), []).unwrap();
        }
        let secrets = scan(&folder, &[".env.0".into()], &|| false).unwrap();
        let notice = secrets.notice().unwrap();
        assert!(!notice.contains(".env.0") && !notice.contains(".env.5"));
        assert!(notice.contains("and 1 more") && notice.contains("QUESTION FOR THE LEAD:"));
        assert_eq!(secrets.hidden().len(), 6);
        let lines = secrets.result_lines(&secrets.hidden());
        assert_eq!(
            lines[0],
            ".env was hidden from the programs of this order. To allow it: --may-read .env"
        );
        assert_eq!(
            lines[5],
            "Hidden as well: 1 more. The last line of the output names them."
        );
        assert_eq!(
            secrets.result_lines(&[]),
            [".env.0 could be read by the programs of this order."]
        );
        assert_eq!(lines.last(), secrets.result_lines(&[]).last());
    }

    #[test]
    fn order_masks_follow_identities_and_leave_new_files_visible() {
        let (_temp, folder) = project();
        fs::create_dir(folder.join("before")).unwrap();
        fs::rename(folder.join(".env"), folder.join("before/.env")).unwrap();
        fs::hard_link(folder.join("before/.env"), folder.join("alias")).unwrap();
        fs::write(folder.join("ordinary"), "velderleaf").unwrap();
        symlink("ordinary", folder.join(".env.link")).unwrap();
        let secrets = scan(&folder, &[], &|| false).unwrap();
        fs::rename(folder.join("before"), folder.join("after")).unwrap();
        fs::write(folder.join(".env"), "quillfern").unwrap();
        #[cfg(target_os = "macos")]
        assert_eq!(
            hides(&secrets, &folder),
            [
                ".env.link",
                "after/.env",
                "alias",
                "before/.env",
                "ordinary"
            ]
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            hides(&secrets, &folder),
            ["after/.env", "alias", "ordinary"]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_box_remembers_where_it_masks_a_moved_private_file() {
        let (_temp, folder) = project();
        fs::create_dir(folder.join("before")).unwrap();
        fs::rename(folder.join(".env"), folder.join("before/.env")).unwrap();
        let secrets = Arc::new(scan(&folder, &[], &|| false).unwrap());
        let sandbox = Sandbox::new(&folder, &[], vec![], &|| false)
            .unwrap()
            .hiding(Some(secrets), true)
            .unwrap();
        fs::rename(folder.join("before"), folder.join("after")).unwrap();
        let (_, private_files) = sandbox.command_with_secrets(Path::new("unused")).unwrap();
        fs::write(folder.join("replacement"), []).unwrap();
        fs::rename(folder.join("replacement"), folder.join("after/.env")).unwrap();
        assert!(private_files.stale());
    }

    #[test]
    fn a_new_box_masks_both_names_of_a_replaced_private_file() {
        let (_temp, folder) = project();
        let secrets = Arc::new(scan(&folder, &[], &|| false).unwrap());
        let sandbox = Sandbox::new(&folder, &[], vec![], &|| false)
            .unwrap()
            .hiding(Some(secrets), true)
            .unwrap();
        let path = folder.join(".env");
        let second = folder.join("second");
        let replacement = folder.join("replacement");
        fs::write(&second, []).unwrap();
        fs::hard_link(&second, &replacement).unwrap();
        fs::rename(&replacement, &path).unwrap();
        let (_, masks, _) = sandbox.order_masks().unwrap();
        for path in [path, second] {
            assert!(masks.iter().any(|mask| mask.path == path), "{path:?}");
        }
    }

    /// Many programs save a file by putting a new one in its place. The new one has another
    /// number, and what it holds is as private.
    #[test]
    fn order_file_tools_refuse_a_private_file_that_was_saved_anew() {
        let (_temp, folder) = project();
        fs::create_dir(folder.join(".private")).ok();
        fs::write(folder.join(".private/key"), "brindlewort").unwrap();
        let secrets = Arc::new(scan(&folder, &[], &|| false).unwrap());
        let sandbox = Sandbox::new(&folder, &[], vec![], &|| false).unwrap();
        let sandbox = sandbox.hiding(Some(secrets), true).unwrap();
        for name in [".env", ".private/key"] {
            assert!(sandbox.read(&folder.join(name)).is_err(), "{name}");
            fs::write(folder.join("new"), "velderleaf").unwrap();
            fs::rename(folder.join("new"), folder.join(name)).unwrap();
            assert!(sandbox.read(&folder.join(name)).is_err(), "{name}");
            let changed = sandbox.change(&folder.join(name), |_| Ok("x".into()), || {});
            assert!(changed.is_err(), "{name}");
        }
    }

    #[test]
    fn order_file_tools_allow_only_the_named_file_and_only_to_read() {
        let (_temp, folder) = project();
        fs::hard_link(folder.join(".env"), folder.join("alias")).unwrap();
        symlink(".env", folder.join("shortcut")).unwrap();
        for allowed in [vec![], vec![PathBuf::from(".env")]] {
            let secrets = Arc::new(scan(&folder, &allowed, &|| false).unwrap());
            let sandbox = Sandbox::new(&folder, &[], vec![], &|| false).unwrap();
            let sandbox = sandbox.hiding(Some(secrets), true).unwrap();
            assert_eq!(
                sandbox.read(&folder.join(".env")).is_ok(),
                !allowed.is_empty()
            );
            for name in ["alias", "shortcut"] {
                assert!(sandbox.read(&folder.join(name)).is_err(), "{name}");
                assert!(
                    sandbox
                        .change(&folder.join(name), |_| Ok("changed".into()), || {})
                        .is_err()
                );
            }
            assert!(
                sandbox
                    .change(&folder.join(".env"), |_| Ok("changed".into()), || {})
                    .is_err()
            );
        }
    }

    #[test]
    fn an_order_can_read_a_named_outside_file_through_a_private_link() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let folder = root.join("project");
        fs::create_dir(&folder).unwrap();
        let target = root.join("outside");
        fs::write(&target, "outside\n").unwrap();
        symlink(&target, folder.join(".env")).unwrap();
        let read = [Place::named(&target).unwrap()];
        let secrets = Arc::new(scan(&folder, &[], &|| false).unwrap());
        let sandbox = Sandbox::new(&folder, &read, vec![], &|| false)
            .unwrap()
            .hiding(Some(secrets), true)
            .unwrap();
        let output = sandbox
            .command(&sandbox.launcher().unwrap())
            .unwrap()
            .args(["-c", "cat .env"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"outside\n");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{fs, io::Write, os::unix::fs::symlink};

    #[test]
    fn what_a_killed_nuvo_left_of_a_linux_box() {
        use std::{io::BufRead, process::Stdio};

        const MODE: &str = "NUVO_TEST_LINUX_BOX";
        const READY: &str = "box ready";
        match env::var(MODE).as_deref() {
            Ok("box") => {
                let project = env::current_dir().unwrap();
                let sandbox = Sandbox::new(&project, &[], Vec::new(), &|| false).unwrap();
                let (_, mut file, _writing) = sandbox.output.as_ref().unwrap().file().unwrap();
                file.write_all(b"output from the box\n").unwrap();
                let mut boxed = sandbox
                    .command(&sandbox.launcher().unwrap())
                    .unwrap()
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                boxed
                    .stdin
                    .as_mut()
                    .unwrap()
                    .write_all(
                        b"set -e\nfor dir in \"$HOME\" /tmp /dev/shm; do\n\
                    test \"$(stat -f -c %T \"$dir\")\" = tmpfs\n\
                    echo fixture > \"$dir/nuvo-crash-fixture\"\n\
                    done\nprintf 'box ready\\n'\nread -r keep_open\n",
                    )
                    .unwrap();
                let mut reply = String::new();
                std::io::BufReader::new(boxed.stdout.take().unwrap())
                    .read_line(&mut reply)
                    .unwrap();
                assert_eq!(reply.trim_end(), READY);
                println!("{READY}");
                io::copy(&mut io::stdin().lock(), &mut io::sink()).unwrap();
                drop(boxed.stdin.take());
                boxed.wait().unwrap();
                return;
            }
            Ok("clean") => {
                crate::Config::from_env().unwrap();
                return;
            }
            _ => {}
        }

        let fixture = tempfile::tempdir().unwrap();
        let fixture = fixture.path().canonicalize().unwrap();
        let home = fixture.join("home");
        let temp = fixture.join("temp");
        let project = fixture.join("project");
        for place in [&home, &temp, &project] {
            fs::create_dir(place).unwrap();
        }
        let child = |mode| {
            let mut command = Command::new(env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "sandbox::tests::what_a_killed_nuvo_left_of_a_linux_box",
                    "--nocapture",
                ])
                .env(MODE, mode)
                .env("HOME", &home)
                .env("NUVO_HOME", &home)
                .env_remove("NUVO_PROVIDER_KEY")
                .env("TMPDIR", &temp)
                .current_dir(&project);
            command
        };
        let mut nuvo = child("box")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = nuvo.stdout.take().unwrap();
        if !io::BufReader::new(stdout)
            .lines()
            .any(|line| line.unwrap() == READY)
        {
            assert!(!nuvo.wait().unwrap().success());
            panic!("The box did not start.");
        }
        nuvo.kill().unwrap();
        nuvo.wait().unwrap();
        let root = fs::read_dir(&temp).unwrap().next().unwrap().unwrap().path();
        assert!(
            fs::read_dir(&root)
                .unwrap()
                .flatten()
                .any(|entry| entry.path().is_dir())
        );
        assert!(child("clean").status().unwrap().success());
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&temp).unwrap().count(), 1);
        let mut entries = fs::read_dir(&root).unwrap();
        assert_eq!(entries.next().unwrap().unwrap().file_name(), "lock");
        assert!(entries.next().is_none());
    }

    #[test]
    fn a_full_tmp_leaves_the_order_shell_ready_to_clear_it() {
        use crate::shell::Shell;
        use std::sync::atomic::AtomicBool;

        const SIZE: u64 = 4 << 20;
        let temp = tempfile::tempdir().unwrap();
        let sandbox = Sandbox::new(temp.path(), &[], Vec::new(), &|| false).unwrap();
        let stop = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut shell = system::TEST_TMPFS_SIZE
            .with(|size| {
                size.set(Some(SIZE));
                let shell = Shell::order(sandbox, deadline, &stop);
                size.set(None);
                shell
            })
            .unwrap();
        let mut run = |command: &str| shell.run(command, Duration::from_secs(5), &stop).unwrap();
        let capacity = run("df -B1 --output=size /tmp | tail -n 1");
        assert_eq!(capacity.text.trim().parse::<u64>(), Ok(SIZE));
        let before = run("BASH_COMPAT=5.0 && stayed=yes");
        assert_eq!(before.exit, Some(0), "{}", before.text);
        let bytes = SIZE + (2 << 20);
        let full = run(&format!("LC_ALL=C head -c {bytes} /dev/zero > /tmp/x"));
        assert_eq!(full.exit, Some(1), "{}", full.text);
        assert!(
            full.text.contains("No space left on device"),
            "{}",
            full.text
        );
        let shared =
            run("df -B1 --output=size /dev/shm | tail -n 1; echo x > /dev/shm/x && rm /dev/shm/x");
        assert_eq!(
            shared.text.trim().parse::<u64>(),
            Ok(SIZE),
            "{}",
            shared.text
        );
        assert_ne!(run("echo x > /dev/x").exit, Some(0));
        let ready = run("rm /tmp/x; echo ready > /tmp/y; cat /tmp/y");
        assert_eq!(ready.exit, Some(0), "{}", ready.text);
        assert_eq!(ready.text, "ready");
        assert_eq!(run("echo \"$stayed\"").text, "yes");
    }

    #[test]
    fn a_value_for_the_box_is_no_argument_and_does_not_reach_bubblewrap() {
        let temp = tempfile::tempdir().unwrap();
        let env = vec![("LOCPATH".to_owned(), "value 7".to_owned())];
        let sandbox = Sandbox::new(temp.path(), &[], env, &|| false).unwrap();
        let mut command = sandbox.command(&sandbox.launcher().unwrap()).unwrap();
        let has = |text: &std::ffi::OsStr| text.to_string_lossy().contains("value 7");
        assert!(!command.get_args().any(has));
        assert!(!command.get_envs().any(|(_, value)| value.is_some_and(has)));
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"echo $LOCPATH; ls /proc/self/fd | wc -l")
            .unwrap();
        let said = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
        // Its three streams and the folder `ls` reads: nothing of ours is left open.
        assert_eq!(said, "value 7\n4\n");
    }

    #[test]
    fn what_holds_git_settings_or_cannot_be_looked_into_stays_as_it_is() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        for name in [
            ".git",
            "a/.git",
            "b",
            "store/b ",
            "dark/x",
            "d",
            "e",
            ".bare/worktrees/e",
            "f",
            "m/refs",
            "m/objects",
            "m/x/.git",
            "a/.git/hooks",
            "a/.git/info",
            "scripts",
        ] {
            fs::create_dir_all(folder.join(name)).unwrap();
        }
        fs::write(folder.join("b/.git"), "gitdir: ../store/b \n").unwrap();
        // A file that names the folder with the data, as `git worktree` and submodules make it.
        fs::write(
            folder.join("d/.git"),
            format!("gitdir: {}\n", outside.path().display()),
        )
        .unwrap();
        fs::write(folder.join("e/.git"), "gitdir: ../.bare/worktrees/e\n").unwrap();
        fs::write(folder.join(".bare/worktrees/e/commondir"), "../..\n").unwrap();
        fs::write(folder.join("f/.git"), "no file of git").unwrap();
        fs::write(folder.join("m/HEAD"), "ref: refs/heads/main\n").unwrap();
        // Links to single files, as people make them for their hooks.
        for (link, file) in [
            ("a/.git/hooks/pre-commit", "scripts/check"),
            ("a/.git/info/exclude", "scripts/exclude"),
        ] {
            fs::write(folder.join(file), "as it was").unwrap();
            symlink(Path::new("../../..").join(file), folder.join(link)).unwrap();
        }
        // Its objects lie beside it. And three names that say nothing yet.
        for name in ["o", "n/HEAD", "n/objects", "n/refs"] {
            fs::create_dir_all(folder.join(name)).unwrap();
        }
        fs::remove_dir(folder.join("m/objects")).unwrap();
        symlink("../o", folder.join("m/objects")).unwrap();
        let look = |folder: &Path, stop: bool| {
            let mut fixed = BTreeSet::new();
            projects_inside(folder, &|| stop, &mut fixed).map(|()| fixed)
        };
        let all = |more: &[&str]| -> BTreeSet<PathBuf> {
            let git = [
                "a/.git",
                "b/.git",
                "store/b ",
                "d/.git",
                "e/.git",
                ".bare",
                "f/.git",
                "m",
                "o",
                "scripts/check",
                "scripts/exclude",
            ];
            git.iter()
                .chain(more)
                .map(|name| folder.join(name))
                .collect()
        };
        assert_eq!(look(&folder, false).unwrap(), all(&[]));
        assert!(look(&folder, true).is_err());
        if rustix::process::geteuid().is_root() {
            return; // The first user may look into everything.
        }
        let mode = |mode| {
            fs::set_permissions(folder.join("dark"), fs::Permissions::from_mode(mode)).unwrap()
        };
        for dark in [0o000, 0o100, 0o300] {
            mode(dark);
            assert_eq!(look(&folder, false).unwrap(), all(&["dark"]), "{dark:o}");
        }
        // Git starts a hook also from a folder that it cannot list. Which file that is stays unknown.
        let hooks = folder.join("a/.git/hooks");
        fs::set_permissions(&hooks, fs::Permissions::from_mode(0o300)).unwrap();
        let why = look(&folder, false).unwrap_err();
        assert!(why.contains("a/.git/hooks"), "{why}");
        fs::set_permissions(&hooks, fs::Permissions::from_mode(0o700)).unwrap();
        // The owner of a folder can open it for itself, but not in the box.
        let sandbox = Sandbox::new(&folder, &[], Vec::new(), &|| false).unwrap();
        let mut command = sandbox.command(&sandbox.launcher().unwrap()).unwrap();
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let tries = "chmod 700 dark; echo x > .bare/config; echo x > e/.git; echo x > e/new";
        child
            .stdin
            .take()
            .unwrap()
            .write_all(tries.as_bytes())
            .unwrap();
        child.wait().unwrap();
        assert!(fs::read_dir(folder.join("dark")).is_err());
        mode(0o700);
        assert!(!folder.join(".bare/config").exists() && folder.join("e/new").exists());
        assert!(
            fs::read_to_string(folder.join("e/.git"))
                .unwrap()
                .starts_with("gitdir")
        );
        // The data of the working copy itself, beside it.
        fs::remove_dir(folder.join(".git")).unwrap();
        fs::write(folder.join(".git"), "gitdir: ./.bare\n").unwrap();
        fs::remove_file(folder.join("e/.git")).unwrap();
        let sandbox = Sandbox::new(&folder, &[], Vec::new(), &|| false).unwrap();
        assert!(
            sandbox
                .change(&folder.join(".bare/config"), |_| Ok("x".into()), || {})
                .is_err()
        );
        // What cannot be protected: git data around its own working copies, and a link.
        let refused = |folder: &Path| match Sandbox::new(folder, &[], Vec::new(), &|| false) {
            Ok(_) => panic!("started in {}", folder.display()),
            Err(why) => why,
        };
        fs::create_dir(folder.join(".bare/tree")).unwrap();
        fs::write(folder.join(".bare/tree/.git"), "gitdir: ../worktrees/e\n").unwrap();
        assert!(refused(&folder.join(".bare")).contains("holds the git data of"));
        assert!(refused(&folder.join("m")).contains("is git data itself"));
        // Git reads only up to the zero.
        fs::write(folder.join("f/.git"), "gitdir: ../store\0x\n").unwrap();
        assert!(refused(&folder).contains("f/.git"));
        fs::remove_file(folder.join("f/.git")).unwrap();
        symlink("../a/.git", folder.join("f/.git")).unwrap();
        assert!(refused(&folder).contains("f/.git is no file or folder of its own"));
        // Nobody writes into this pipe: it must not hold the start.
        fs::remove_file(folder.join("f/.git")).unwrap();
        let pipe = folder.join("a/.git/commondir");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(pipe)
                .status()
                .unwrap()
                .success()
        );
        assert!(refused(&folder).contains("commondir"));
    }

    #[test]
    fn a_read_place_behind_a_link_is_found_by_its_name_too() {
        let temp = tempfile::tempdir().unwrap();
        let top = temp.path().canonicalize().unwrap();
        for folder in ["work", "disk/registry", "disk/other"] {
            fs::create_dir_all(top.join(folder)).unwrap();
        }
        fs::write(top.join("disk/registry/crate"), "there").unwrap();
        fs::write(top.join("disk/other/crate"), "not named").unwrap();
        fs::create_dir(top.join("home")).unwrap();
        symlink(top.join("disk"), top.join("home/.cargo")).unwrap();
        symlink(top.join("disk/registry"), top.join("work/inside")).unwrap();
        let name = top.join("home/.cargo/registry");
        let read = [&name, &top.join("work/inside")].map(|path| Place::named(path).unwrap());
        for sandbox in [Sandbox::new, Sandbox::read_only] {
            let sandbox = sandbox(&top.join("work"), &read, Vec::new(), &|| false).unwrap();
            for place in ["disk", "home/.cargo", "work/inside/../../disk"] {
                let file = top.join(place).join("registry/crate");
                assert!(sandbox.read(&file).is_ok(), "{}", file.display());
                let other = top.join(place).join("other/crate");
                assert!(sandbox.read(&other).is_err(), "{}", other.display());
            }
            let new = |_: Option<&str>| Ok("changed".into());
            assert!(sandbox.change(&name.join("crate"), new, || {}).is_err());
            assert_eq!(
                sandbox
                    .mounts
                    .iter()
                    .filter(|mount| mount.at == name)
                    .count(),
                1
            );
        }
    }

    #[test]
    fn file_tools_read_source_in_credentials_folders_but_not_secrets() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let credentials = folder.join("src/credentials");
        fs::create_dir_all(&credentials).unwrap();
        fs::write(credentials.join("mod.rs"), "// ordinary source").unwrap();
        fs::write(credentials.join("store.json"), "{}").unwrap();
        symlink("store.json", credentials.join("alias.rs")).unwrap();
        let sandbox = Sandbox::new(&folder, &[], Vec::new(), &|| false).unwrap();
        assert!(sandbox.read(&credentials.join("mod.rs")).is_ok());
        for name in ["store.json", "alias.rs"] {
            assert!(matches!(
                sandbox.read(&credentials.join(name)),
                Err(ToolError::Refused(_))
            ));
        }
    }

    /// Three runs ended there, because nothing said that the file was named with `--read`.
    #[test]
    fn a_file_named_for_reading_stays_and_the_refusal_says_so() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        for name in ["named.rs", "other.rs"] {
            fs::write(folder.join(name), "old\n").unwrap();
        }
        fs::create_dir(folder.join(".git")).unwrap();
        let read = [Place::named(&folder.join("named.rs")).unwrap()];
        let sandbox = Sandbox::new(&folder, &read, Vec::new(), &|| false).unwrap();
        let change = |path: &Path| sandbox.change(path, |_| Ok("new\n".into()), || {});
        assert!(change(&folder.join("other.rs")).is_ok());
        for (path, why) in [
            (folder.join("named.rs"), "was given only to read"),
            (folder.join(".git/config"), "Git's own data"),
            (folder.join(".env"), "may hold a key"),
            (folder.join("none/../../x"), "goes back"),
            ("/nowhere/no such place/x".into(), "neither in the project"),
        ] {
            let Err(ToolError::Refused(said)) = change(&path) else {
                panic!("{} was not refused", path.display());
            };
            assert!(said.contains(why), "{}: {said}", path.display());
            let named = said.contains(&*path.display().to_string());
            assert_eq!(named, path.starts_with(&folder), "{said}");
        }
        assert_eq!(
            fs::read_to_string(folder.join("named.rs")).unwrap(),
            "old\n"
        );
    }

    #[test]
    fn file_tools_confine_reads_and_writes_through_links_and_parent_steps() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let work = folder.join("work");
        let outside = folder.join("outside");
        let read = folder.join("read");
        for directory in [
            &work,
            &outside,
            &read,
            &work.join(".git"),
            &work.join("sub"),
        ] {
            fs::create_dir(directory).unwrap();
            fs::write(directory.join("file.txt"), "original").unwrap();
        }
        fs::create_dir(work.join("readonly")).unwrap();
        fs::write(work.join("readonly/file.txt"), "original").unwrap();
        symlink(outside.join("file.txt"), work.join("outside.txt")).unwrap();
        symlink(outside.join("missing.txt"), work.join("dangling.txt")).unwrap();
        symlink(".git/file.txt", work.join("git.txt")).unwrap();
        symlink("readonly/file.txt", work.join("readonly.txt")).unwrap();
        symlink("file.txt", work.join("inside.txt")).unwrap();

        let sandbox = Sandbox::new(
            &work,
            &[&read, &work.join("readonly")].map(|path| Place::named(path).unwrap()),
            Vec::new(),
            &|| false,
        )
        .unwrap();
        let edit = |path: &Path| {
            sandbox.change(
                path,
                |old| {
                    assert!(old.is_none_or(|text| text == "original"));
                    Ok("changed".into())
                },
                || {},
            )
        };

        for name in [
            "../outside/file.txt",
            "../outside/new.txt",
            "outside.txt",
            "dangling.txt",
            ".git/file.txt",
            ".git/new.txt",
            "sub/../.git/file.txt",
            "git.txt",
            "../read/file.txt",
            "readonly/file.txt",
            "readonly.txt",
        ] {
            assert!(edit(&work.join(name)).is_err(), "wrote {name}");
        }
        for name in [
            "outside.txt",
            "../outside/file.txt",
            "../outside",
            "dangling.txt",
        ] {
            assert!(sandbox.read(&work.join(name)).is_err(), "read {name}");
        }
        assert!(sandbox.read(&outside.join("file.txt")).is_err());
        for path in [
            read.join("file.txt"),
            work.join(".git/file.txt"),
            "/etc/passwd".into(),
        ] {
            assert!(
                sandbox.read(&path).is_ok(),
                "could not read {}",
                path.display()
            );
        }
        assert_eq!(
            edit(&work.join("sub/../inside.txt")).unwrap().0.as_deref(),
            Some("original")
        );
        assert_eq!(edit(&work.join("new/nested/file.txt")).unwrap().0, None);
        assert_eq!(
            fs::read_to_string(work.join("file.txt")).unwrap(),
            "changed"
        );
        assert_eq!(
            fs::read_to_string(work.join("new/nested/file.txt")).unwrap(),
            "changed"
        );
        assert_eq!(
            fs::read_to_string(outside.join("file.txt")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::read_to_string(work.join(".git/file.txt")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::read_to_string(read.join("file.txt")).unwrap(),
            "original"
        );
        assert!(!outside.join("new.txt").exists());
        assert!(!outside.join("missing.txt").exists());
        assert!(!work.join(".git/new.txt").exists());
    }
}
