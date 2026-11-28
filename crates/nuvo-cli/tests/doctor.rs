// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};

use nuvo_cli::doctor::{self, Check};

fn mode(path: &Path, permission: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(permission)).unwrap();
}

#[test]
fn doctor_checks_install_private_config_root_and_provider_slots_without_echo() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let config = root.join("fixture-private-config");
    let journal = root.join("journal");
    fs::create_dir(&journal).unwrap();
    mode(&journal, 0o700);
    let mut profile = serde_json::json!({
        "schema_version":1, "journal_root":journal,
        "provider_catalogue":{"slots":[{
            "id":"fixture","provider":"fixture","wire":"openai-chat-completions",
            "base_url":"http://127.0.0.1:9/v1","models":["fixture"],"auth":"loopback-without-key"
        }]},
        "provider_slots":["fixture"]
    });
    fs::write(&config, profile.to_string()).unwrap();
    mode(&config, 0o600);
    let report = doctor::inspect(&config);
    assert!(report.ok());
    assert_eq!(report.provider_slots, Check::Pass);
    assert!(!report.to_string().contains("fixture"));
    assert!(!report.to_string().contains("127.0.0.1"));
    mode(&journal, 0o755);
    assert_eq!(doctor::inspect(&config).journal_root, Check::Refused);
    profile["provider_slots"] = serde_json::json!(["missing"]);
    fs::write(&config, profile.to_string()).unwrap();
    assert_eq!(doctor::inspect(&config).provider_slots, Check::Refused);
    let link = root.join("alias");
    symlink(&config, &link).unwrap();
    let refused = doctor::inspect(&link);
    assert_eq!(refused.config, Check::Refused);
    assert!(!refused.to_string().contains("alias"));
}
