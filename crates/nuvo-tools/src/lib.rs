// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! In-process file tools. Invocations consume authority from the workspace guard.

use nuvo_guard::{
    AuthorizedCall, DirectoryEntry, Effect, EffectGate, Guard, GuardRefusal, MAX_FILE_BYTES,
    Request, WorkspaceGuard,
};

pub use nuvo_guard::FileOperation;

pub const TOOL_NAMES: [&str; 5] = ["read", "list", "grep", "write", "edit"];
const MAX_MATCHES: usize = 256;

pub trait FileTools {
    type AuthorizedCall;
    type Output;
    type Error;

    fn invoke(&mut self, call: Self::AuthorizedCall) -> Result<Self::Output, Self::Error>;
}

pub enum Tool {
    Read,
    List,
    /// Literal, case-sensitive search of one UTF-8 file.
    Grep {
        needle: String,
    },
    Write {
        bytes: Vec<u8>,
    },
    /// Replace one exact occurrence of `old` in a UTF-8 file.
    Edit {
        old: String,
        new: String,
    },
}

impl Tool {
    pub fn operation(&self) -> FileOperation {
        match self {
            Self::Read => FileOperation::Read,
            Self::List => FileOperation::List,
            Self::Grep { .. } => FileOperation::Grep,
            Self::Write { .. } => FileOperation::Write,
            Self::Edit { .. } => FileOperation::Edit,
        }
    }

    pub fn authorize(
        self,
        guard: &WorkspaceGuard,
        path: &str,
    ) -> Result<AuthorizedTool, FileToolError> {
        let guard = guard.authorize(Request {
            operation: self.operation(),
            path: path.to_owned(),
        })?;
        Ok(AuthorizedTool { guard, tool: self })
    }
}

pub struct AuthorizedTool {
    guard: AuthorizedCall,
    tool: Tool,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Match {
    /// One-based line number.
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Output {
    Read(Vec<u8>),
    List(Vec<DirectoryEntry>),
    Grep(Vec<Match>),
    Write(Effect),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileToolError {
    Guard(GuardRefusal),
    Evidence,
    InvalidInput,
    NotUtf8,
    EditMismatch,
    LimitExceeded,
}

impl FileToolError {
    pub const fn contract_code(self) -> &'static str {
        match self {
            Self::Guard(error) => error.contract_code(),
            Self::Evidence => "input_unavailable",
            Self::InvalidInput | Self::NotUtf8 | Self::EditMismatch => "invalid_input",
            Self::LimitExceeded => "guard_denied",
        }
    }
}

impl From<GuardRefusal> for FileToolError {
    fn from(refusal: GuardRefusal) -> Self {
        Self::Guard(refusal)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct EvidenceRefusal;

/// The engine supplies the run-bound filter and journal. `verify_path`
/// authorizes retaining the path unchanged. `filter_and_admit` returns only
/// the filtered bytes whose digest and admission are already durable for this
/// call. An error releases no snapshot to the tool or model.
pub trait Evidence: EffectGate {
    fn verify_path(&mut self, path: &str) -> Result<(), EvidenceRefusal>;

    fn filter_and_admit(&mut self, path: &str, contents: &[u8])
    -> Result<Vec<u8>, EvidenceRefusal>;
}

pub struct Tools<E> {
    evidence: E,
}

impl<E: Evidence> Tools<E> {
    pub fn new(evidence: E) -> Self {
        Self { evidence }
    }

    pub fn into_evidence(self) -> E {
        self.evidence
    }

    pub fn run(
        &mut self,
        guard: &WorkspaceGuard,
        path: &str,
        tool: Tool,
    ) -> Result<Output, FileToolError> {
        self.invoke(tool.authorize(guard, path)?)
    }

    pub fn invoke_authorized(&mut self, call: AuthorizedTool) -> Result<Output, FileToolError> {
        self.invoke(call)
    }

    fn admit(&mut self, path: &str, bytes: &[u8]) -> Result<Vec<u8>, FileToolError> {
        let filtered = self
            .evidence
            .filter_and_admit(path, bytes)
            .map_err(|_| FileToolError::Evidence)?;
        if filtered.len() > MAX_FILE_BYTES {
            return Err(FileToolError::LimitExceeded);
        }
        Ok(filtered)
    }
}

impl<E: Evidence> FileTools for Tools<E> {
    type AuthorizedCall = AuthorizedTool;
    type Output = Output;
    type Error = FileToolError;

    fn invoke(&mut self, call: AuthorizedTool) -> Result<Output, FileToolError> {
        let path = call.guard.path();
        self.evidence
            .verify_path(path)
            .map_err(|_| FileToolError::Evidence)?;
        match call.tool {
            Tool::Read => Ok(Output::Read(self.admit(path, &call.guard.snapshot()?)?)),
            Tool::List => {
                let entries = call.guard.children()?;
                for entry in &entries {
                    self.evidence
                        .verify_path(entry.path())
                        .map_err(|_| FileToolError::Evidence)?;
                }
                Ok(Output::List(entries))
            }
            Tool::Grep { needle } => {
                if needle.is_empty() || needle.contains(['\n', '\r']) {
                    return Err(FileToolError::InvalidInput);
                }
                if needle.len() > MAX_FILE_BYTES {
                    return Err(FileToolError::LimitExceeded);
                }
                let input = self.admit(path, &call.guard.snapshot()?)?;
                Ok(Output::Grep(grep(&input, &needle)?))
            }
            Tool::Write { bytes } => {
                if bytes.len() > MAX_FILE_BYTES {
                    return Err(FileToolError::LimitExceeded);
                }
                let effect = call
                    .guard
                    .prepare_write()?
                    .apply(&bytes, &mut self.evidence)?;
                Ok(Output::Write(effect))
            }
            Tool::Edit { old, new } => {
                if old.is_empty() {
                    return Err(FileToolError::InvalidInput);
                }
                if old.len() > MAX_FILE_BYTES || new.len() > MAX_FILE_BYTES {
                    return Err(FileToolError::LimitExceeded);
                }
                let prepared = call.guard.prepare_write()?;
                let preimage = prepared.edit_preimage()?;
                let filtered = self.admit(path, preimage)?;
                if filtered != preimage {
                    return Err(FileToolError::Evidence);
                }
                let updated = edit(&filtered, &old, &new)?;
                let effect = prepared.apply(&updated, &mut self.evidence)?;
                Ok(Output::Write(effect))
            }
        }
    }
}

fn grep(input: &[u8], needle: &str) -> Result<Vec<Match>, FileToolError> {
    let text = std::str::from_utf8(input).map_err(|_| FileToolError::NotUtf8)?;
    let mut hits = Vec::new();
    for (line, text) in text.lines().enumerate() {
        if text.contains(needle) {
            if hits.len() == MAX_MATCHES {
                return Err(FileToolError::LimitExceeded);
            }
            hits.push(Match {
                line: line + 1,
                text: text.to_owned(),
            });
        }
    }
    Ok(hits)
}

fn edit(input: &[u8], old: &str, new: &str) -> Result<Vec<u8>, FileToolError> {
    let text = std::str::from_utf8(input).map_err(|_| FileToolError::NotUtf8)?;
    let mut matches = text.match_indices(old);
    let Some((position, _)) = matches.next() else {
        return Err(FileToolError::EditMismatch);
    };
    if matches.next().is_some() {
        return Err(FileToolError::EditMismatch);
    }
    let end = position + old.len();
    // An overlapping match is ambiguous as well.
    let next_character = position
        + old
            .chars()
            .next()
            .ok_or(FileToolError::InvalidInput)?
            .len_utf8();
    if next_character < end
        && text[next_character..]
            .find(old)
            .is_some_and(|offset| next_character + offset < end)
    {
        return Err(FileToolError::EditMismatch);
    }
    let length = input.len() - old.len() + new.len();
    if length > MAX_FILE_BYTES {
        return Err(FileToolError::LimitExceeded);
    }
    let mut updated = Vec::with_capacity(length);
    updated.extend_from_slice(&input[..position]);
    updated.extend_from_slice(new.as_bytes());
    updated.extend_from_slice(&input[end..]);
    Ok(updated)
}
