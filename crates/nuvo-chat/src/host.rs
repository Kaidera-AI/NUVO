//! What KOS says about the chat this program serves. KOS does not hand the choice "Full access"
//! to the program, so it is read where KOS keeps it, at each question: the person may change it.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

/// The chat in KOS that this program serves.
pub(crate) struct Host {
    data: PathBuf,
    chat: String,
    /// A run without tools: KOS refuses each of its questions, and its record can still say
    /// Full access.
    tool_free: AtomicBool,
}

impl Host {
    pub(crate) fn new(data: PathBuf, chat: String) -> Self {
        Self {
            data,
            chat,
            tool_free: AtomicBool::new(false),
        }
    }

    /// None when no KOS started this program.
    pub(crate) fn of_environment() -> Option<Self> {
        let data = std::env::var_os("KOS_USER_DATA_PATH")?;
        let chat = std::env::var("KOS_AGENT_SESSION_ID").ok()?;
        Some(Self::new(data.into(), chat))
    }

    /// Only a clear "full-access" counts. What cannot be read is asked about as before.
    pub(crate) fn full_access(&self) -> bool {
        !self.tool_free.load(Ordering::Relaxed)
            && self.own_profile()
            && self.mode().as_deref() == Some("full-access")
    }

    /// KOS runs what must have no tools in a folder of its own, below `acp-tool-free`.
    pub(crate) fn opened(&self, folder: &Path) {
        let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        if real(folder).starts_with(real(&self.data).join("acp-tool-free")) {
            self.tool_free.store(true, Ordering::Relaxed);
        }
    }

    /// A team in the cloud can forbid Full access while the chat still carries the choice, and
    /// only KOS knows whether it does. So with such a profile every question goes to KOS.
    fn own_profile(&self) -> bool {
        let Ok(text) = fs::read(self.data.join("kos-profile-index.json")) else {
            return false;
        };
        let Ok(index) = serde_json::from_slice::<Value>(&text) else {
            return false;
        };
        let active = &index["activeProfileId"];
        index["profiles"]
            .as_array()
            .and_then(|all| all.iter().find(|profile| profile["id"] == *active))
            .is_some_and(|profile| profile.get("cloud").is_none())
    }

    fn mode(&self) -> Option<String> {
        let file = self.data.join("agent-session-domain.db");
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let records = Connection::open_with_flags(file, flags).ok()?;
        records.busy_timeout(Duration::from_secs(2)).ok()?;
        records
            .query_row(
                "SELECT json_extract(record_json, '$.permissionMode') \
                 FROM agent_session_records WHERE session_id = ?1",
                [&self.chat],
                |row| row.get(0),
            )
            .ok()?
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A folder as KOS keeps it, with one chat in the given mode.
    pub(crate) fn kos(mode: &str) -> (tempfile::TempDir, Host) {
        let data = tempfile::tempdir().unwrap();
        fs::write(
            data.path().join("kos-profile-index.json"),
            r#"{"activeProfileId":"own","profiles":[{"id":"own","kind":"local"}]}"#,
        )
        .unwrap();
        let records = Connection::open(data.path().join("agent-session-domain.db")).unwrap();
        records
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE agent_session_records (session_id TEXT PRIMARY KEY, record_json TEXT NOT NULL);",
            )
            .unwrap();
        records
            .execute(
                "INSERT INTO agent_session_records VALUES ('chat', ?1)",
                [format!(r#"{{"permissionMode":"{mode}"}}"#)],
            )
            .unwrap();
        let host = Host::new(data.path().into(), "chat".into());
        (data, host)
    }

    #[test]
    fn a_run_without_tools_never_counts() {
        let (data, host) = kos("full-access");
        let runs = data.path().join("acp-tool-free");
        fs::create_dir_all(runs.join("run-1")).unwrap();
        fs::create_dir(data.path().join("project")).unwrap();
        host.opened(&data.path().join("project"));
        assert!(host.full_access());
        let other_name = data.path().join("link");
        std::os::unix::fs::symlink(runs.join("run-1"), &other_name).unwrap();
        host.opened(&other_name);
        assert!(!host.full_access());
    }

    #[test]
    fn only_full_access_of_an_own_profile_counts() {
        for mode in ["ask", "accept-edits", "auto", "own", ""] {
            assert!(!kos(mode).1.full_access(), "{mode}");
        }
        let (data, host) = kos("full-access");
        assert!(host.full_access());
        assert!(!Host::new(data.path().into(), "another".into()).full_access());
        fs::write(
            data.path().join("kos-profile-index.json"),
            r#"{"activeProfileId":"team","profiles":[{"id":"team","cloud":{}}]}"#,
        )
        .unwrap();
        assert!(!host.full_access());
        fs::remove_file(data.path().join("kos-profile-index.json")).unwrap();
        assert!(!host.full_access());
        assert!(!Host::new("/nowhere".into(), "chat".into()).full_access());
    }
}
