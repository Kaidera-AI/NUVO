// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Authorization and descriptor-backed access to a single admitted workspace.

mod files;
mod policy;

use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};

pub use files::{
    BundleFile, BundleSnapshot, DirectoryEntry, Effect, EffectGate, MAX_FILE_BYTES, PreparedWrite,
    ReadRoot,
};
pub use policy::Rule;
use policy::{RelativePath, Scope};

pub trait Guard {
    type Request;
    type AuthorizedCall;
    type Refusal;

    fn authorize(&self, request: Self::Request) -> Result<Self::AuthorizedCall, Self::Refusal>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileOperation {
    Read,
    List,
    Grep,
    Write,
    Edit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuardRefusal {
    PathOutOfScope,
    PathEscape,
    CredentialPath,
    GuardDenied,
    PathChanged,
    NotFound,
    InputUnavailable,
    LimitExceeded,
    EffectNotAuthorized,
    EffectUncertain,
}

impl GuardRefusal {
    pub const fn contract_code(self) -> &'static str {
        match self {
            Self::PathOutOfScope => "path_out_of_scope",
            Self::PathEscape => "path_escape",
            Self::CredentialPath => "credential_path",
            Self::PathChanged
            | Self::GuardDenied
            | Self::LimitExceeded
            | Self::EffectNotAuthorized => "guard_denied",
            Self::NotFound | Self::InputUnavailable => "input_unavailable",
            Self::EffectUncertain => "effect_uncertain",
        }
    }
}

pub struct Request {
    pub operation: FileOperation,
    pub path: String,
}

#[derive(Clone)]
pub struct WorkspaceGuard {
    workspace: Arc<Workspace>,
    bundle: Option<Arc<BundleSnapshot>>,
}

struct Workspace {
    root_path: PathBuf,
    root: File,
    private: Vec<File>,
    scope: Scope,
}

pub struct AuthorizedCall {
    workspace: Arc<Workspace>,
    operation: FileOperation,
    path: RelativePath,
    bundle: Option<Arc<BundleSnapshot>>,
}

impl WorkspaceGuard {
    /// Open the workspace and check its ancestry before creating any run state.
    pub fn open_workspace_directory(root: &Path) -> Result<File, GuardRefusal> {
        files::open_root(root, &[])
    }

    /// The caller loads these rules from the authenticated admission or
    /// owner-only profile. Any private paths under the workspace, including the
    /// active token and other harness homes, belong in `protected`.
    pub fn open(
        root: &Path,
        read: &[Rule<'_>],
        write: &[Rule<'_>],
        protected: &[Rule<'_>],
    ) -> Result<Self, GuardRefusal> {
        let root_handle = Self::open_workspace_directory(root)?;
        Self::from_directory(root, root_handle, read, write, protected, Vec::new())
    }

    /// Pin the workspace and exclude the admitted private objects by identity.
    pub fn from_directory(
        path: &Path,
        root: File,
        read: &[Rule<'_>],
        write: &[Rule<'_>],
        protected: &[Rule<'_>],
        private: Vec<File>,
    ) -> Result<Self, GuardRefusal> {
        let scope = Scope::new(read, write, protected)?;
        let workspace = Workspace {
            root_path: path.to_owned(),
            root,
            private,
            scope,
        };
        workspace.directory([])?;
        Ok(Self {
            workspace: Arc::new(workspace),
            bundle: None,
        })
    }

    pub fn with_verified_bundle(mut self, bundle: BundleSnapshot) -> Self {
        self.bundle = Some(Arc::new(bundle));
        self
    }
}

impl Guard for WorkspaceGuard {
    type Request = Request;
    type AuthorizedCall = AuthorizedCall;
    type Refusal = GuardRefusal;

    fn authorize(&self, request: Request) -> Result<AuthorizedCall, GuardRefusal> {
        let path = RelativePath::parse(&request.path, request.operation == FileOperation::List)?;
        self.workspace.scope.authorize(&path, request.operation)?;
        Ok(AuthorizedCall {
            workspace: Arc::clone(&self.workspace),
            operation: request.operation,
            path,
            bundle: self.bundle.clone(),
        })
    }
}

impl AuthorizedCall {
    pub fn path(&self) -> &str {
        self.path.as_str()
    }
}
