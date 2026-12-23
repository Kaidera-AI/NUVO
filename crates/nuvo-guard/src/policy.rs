// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use crate::{FileOperation, GuardRefusal};

#[derive(Clone, Copy)]
pub enum Rule<'a> {
    File(&'a str),
    Tree(&'a str),
}

pub(crate) struct RelativePath(String);

impl RelativePath {
    pub(crate) fn parse(path: &str, allow_root: bool) -> Result<Self, GuardRefusal> {
        if path == "." && allow_root {
            return Ok(Self(String::new()));
        }
        if path.is_empty()
            || path.chars().count() > 1024
            || path.split('/').any(|part| {
                part.is_empty()
                    || matches!(part, "." | "..")
                    || part.chars().any(|ch| ch == '\\' || ch.is_control())
            })
        {
            return Err(GuardRefusal::PathEscape);
        }
        Ok(Self(path.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        if self.0.is_empty() { "." } else { &self.0 }
    }

    pub(crate) fn parts(&self) -> impl Iterator<Item = &str> {
        self.0.split('/').filter(|part| !part.is_empty())
    }

    pub(crate) fn child(&self, name: &str) -> Result<Self, GuardRefusal> {
        if name.contains('/') {
            return Err(GuardRefusal::PathEscape);
        }
        let path = if self.0.is_empty() {
            name.to_owned()
        } else {
            format!("{}/{name}", self.0)
        };
        Self::parse(&path, false)
    }
}

struct ScopedRule {
    path: RelativePath,
    tree: bool,
}

impl ScopedRule {
    fn parse(rule: Rule<'_>) -> Result<Self, GuardRefusal> {
        let (name, tree) = match rule {
            Rule::File(name) => (name, false),
            Rule::Tree(name) => (name, true),
        };
        Ok(Self {
            path: RelativePath::parse(name, tree)?,
            tree,
        })
    }

    fn matches(&self, path: &RelativePath, directory: bool) -> bool {
        if self.tree {
            has_prefix(&self.path.0, &path.0)
        } else {
            !directory && self.path.0 == path.0
        }
    }
}

pub(crate) struct Scope {
    read: Vec<ScopedRule>,
    write: Vec<ScopedRule>,
    protected: Vec<ScopedRule>,
}

impl Scope {
    pub(crate) fn new(
        read: &[Rule<'_>],
        write: &[Rule<'_>],
        protected: &[Rule<'_>],
    ) -> Result<Self, GuardRefusal> {
        let parse = |rules: &[Rule<'_>]| {
            rules
                .iter()
                .copied()
                .map(ScopedRule::parse)
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(Self {
            read: parse(read)?,
            write: parse(write)?,
            protected: parse(protected)?,
        })
    }

    pub(crate) fn check_floor(&self, path: &RelativePath) -> Result<(), GuardRefusal> {
        let folded = path.0.to_lowercase();
        if denied_name(path)
            || self.protected.iter().any(|rule| {
                let protected = rule.path.0.to_lowercase();
                has_prefix(&protected, &folded)
            })
        {
            Err(GuardRefusal::CredentialPath)
        } else {
            Ok(())
        }
    }

    pub(crate) fn authorize(
        &self,
        path: &RelativePath,
        op: FileOperation,
    ) -> Result<(), GuardRefusal> {
        self.check_floor(path)?;
        let can_read = || {
            self.read
                .iter()
                .any(|rule| rule.matches(path, op == FileOperation::List))
        };
        let can_write = || self.write.iter().any(|rule| rule.matches(path, false));
        let allowed = match op {
            FileOperation::Read | FileOperation::List | FileOperation::Grep => can_read(),
            FileOperation::Write => can_write(),
            FileOperation::Edit => can_read() && can_write(),
        };
        if allowed {
            Ok(())
        } else {
            Err(GuardRefusal::PathOutOfScope)
        }
    }

    pub(crate) fn write_paths(&self) -> impl Iterator<Item = (&RelativePath, bool)> {
        self.write.iter().map(|rule| (&rule.path, rule.tree))
    }
}

fn has_prefix(prefix: &str, path: &str) -> bool {
    prefix.is_empty()
        || prefix == path
        || path
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn denied_name(path: &RelativePath) -> bool {
    path.parts().any(|part| {
        let name = part.to_lowercase();
        matches!(
            name.as_str(),
            ".env"
                | ".envrc"
                | ".ssh"
                | ".gnupg"
                | ".aws"
                | ".azure"
                | ".kube"
                | ".oci"
                | ".gcloud"
                | "gcloud"
                | ".docker"
                | ".netrc"
                | ".git-credentials"
                | ".npmrc"
                | ".codex"
                | ".claude"
                | ".gemini"
                | ".pi"
                | ".amp"
                | ".cursor"
                | ".opencode"
                | ".orca"
                | ".cortex"
                | ".copilot"
                | ".aider"
                | ".agents"
        ) || name.starts_with(".env.")
            || matches!(
                name.as_str(),
                "application_default_credentials.json" | "credentials.db"
            )
    })
}
