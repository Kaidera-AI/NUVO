// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

mod rust_notices;

use serde::Deserialize;
use std::collections::HashSet;
use std::env;
use std::error::Error;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const LICENCE_PREFIXES: &[&str] = &["LICEN", "COPYING", "NOTICE", "COPYRIGHT", "UNLICENSE"];

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    source: Option<String>,
    manifest_path: PathBuf,
    license: Option<String>,
    repository: Option<String>,
}

#[derive(Default)]
struct Notices {
    packages: Vec<String>,
    texts: Vec<(String, Vec<String>)>,
}

#[allow(
    clippy::disallowed_methods,
    reason = "the release notices tool runs commands serially"
)]
fn command_output(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|error| format!("Could not run {program}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{program} {} failed ({}): {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn sorted_paths(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}

fn read_licences(path: &Path, texts: &mut Vec<String>) -> Result<()> {
    if path.is_file() {
        let bytes = fs::read(path)?;
        let text = String::from_utf8_lossy(&bytes);
        texts.push(text.replace("\r\n", "\n").replace('\r', "\n").trim().into());
    } else if path.is_dir() {
        for child in sorted_paths(path)? {
            // A link to a folder is not followed.
            if !child.is_symlink() || child.is_file() {
                read_licences(&child, texts)?;
            }
        }
    }
    Ok(())
}

fn package_notices<'a>(packages: impl IntoIterator<Item = &'a Package>) -> Result<Notices> {
    let mut notices = Notices::default();
    let mut missing = Vec::new();
    for package in packages {
        let name = format!("{} {}", package.name, package.version);
        let dir = package
            .manifest_path
            .parent()
            .ok_or_else(|| format!("No manifest directory for {name}"))?;
        let mut texts = Vec::new();
        for path in sorted_paths(dir)? {
            let filename = path.file_name().unwrap_or_default().to_string_lossy();
            let filename = filename.to_ascii_uppercase();
            if LICENCE_PREFIXES
                .iter()
                .any(|prefix| filename.starts_with(prefix))
            {
                read_licences(&path, &mut texts)?;
            }
        }
        if texts.is_empty() {
            missing.push(name);
            continue;
        }
        let licence = package
            .license
            .as_deref()
            .filter(|text| !text.is_empty())
            .unwrap_or("see its text below");
        let repository = package.repository.as_deref().unwrap_or_default();
        let summary = format!("{name}  ({licence})  {repository}");
        notices.packages.push(summary.trim_end().into());
        for text in texts {
            // Retain discovery order when two texts have the same list of packages.
            if let Some((_, names)) = notices
                .texts
                .iter_mut()
                .find(|(existing, _)| *existing == text)
            {
                names.push(name.clone());
            } else {
                notices.texts.push((text, vec![name.clone()]));
            }
        }
    }
    if !missing.is_empty() {
        return Err(format!("No licence text: {}", missing.join(", ")).into());
    }
    notices.texts.sort_by(|(_, a), (_, b)| a.cmp(b));
    Ok(notices)
}

fn dependency_notices(target: &str) -> Result<Notices> {
    let tree = command_output(
        "cargo",
        &[
            "tree",
            "--offline",
            "--locked",
            "-p",
            "nuvo-cli",
            "--edges",
            "normal",
            "--target",
            target,
            "--prefix",
            "none",
            "--format",
            "{p}",
        ],
    )?;
    let used: HashSet<_> = tree
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?, fields.next()?.strip_prefix('v')?))
        })
        .collect();
    let metadata = command_output(
        "cargo",
        &[
            "metadata",
            "--offline",
            "--locked",
            "--format-version",
            "1",
            "--filter-platform",
            target,
        ],
    )?;
    let mut packages = serde_json::from_str::<Metadata>(&metadata)?.packages;
    packages.sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
    package_notices(
        packages.iter().filter(|p| {
            p.source.is_some() && used.contains(&(p.name.as_str(), p.version.as_str()))
        }),
    )
}

fn run(target: &str, result: &Path) -> Result<()> {
    let notices = dependency_notices(target)?;
    let version = command_output("rustc", &["--version"])?;
    let rust = rust_notices::read()?;
    let rust_names = rust
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    let count = notices.packages.len();
    let mut out = format!(
        "Software built into NUVO for {target}\n\
         NUVO's own licence and the code it adapted are in LICENSE and NOTICE.\n\
         Where a package offers a choice of licences, any of them may be used.\n\n\
         {count} packages:\n\n{}\n\n\
         Rust's own library ({}), Apache-2.0 OR MIT,\n\
         copyright The Rust Project Developers, https://thanks.rust-lang.org, with parts under\n\
         Unicode-3.0 and these packages: {}\n\n",
        notices.packages.join("\n"),
        version.trim(),
        rust_names.join(", "),
    );
    let line = "=".repeat(78);
    for (text, names) in &notices.texts {
        writeln!(
            out,
            "{line}\nUsed by: {}\n{line}\n\n{text}\n",
            names.join(", ")
        )?;
    }
    for (name, text) in rust {
        writeln!(
            out,
            "{line}\nUsed by Rust's own library: {name}\n{line}\n\n{text}\n"
        )?;
    }
    fs::write(result, &out)?;
    println!(
        "{}: {count} packages, {} different texts, {} bytes",
        result.display(),
        notices.texts.len(),
        out.len()
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [target, result] = args.as_slice() else {
        eprintln!("Usage: cargo run --offline --locked -p nuvo-notices -- <target> <output file>");
        return ExitCode::FAILURE;
    };
    let outcome = target
        .to_str()
        .ok_or_else(|| "The target must be UTF-8.".into())
        .and_then(|target| run(target, Path::new(result)));
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_dependencies_have_licence_texts() {
        let rust = command_output("rustc", &["-vV"]).unwrap();
        let host = rust
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .unwrap();
        let notices = dependency_notices(host).unwrap();
        assert!(
            notices
                .packages
                .iter()
                .any(|line| line.starts_with("reqwest "))
        );
        assert!(
            notices
                .packages
                .iter()
                .any(|line| line.starts_with("flate2 "))
        );
        assert!(
            !notices
                .packages
                .iter()
                .any(|line| { line.starts_with("jsonschema ") || line.starts_with("tempfile ") })
        );
    }

    #[test]
    fn missing_licence_names_the_package() {
        let package = Package {
            name: "invented-package".into(),
            version: "1.2.3".into(),
            source: None,
            // The notice crate has no licence file of its own.
            manifest_path: Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
            license: Some("MIT".into()),
            repository: None,
        };
        let Err(error) = package_notices([&package]) else {
            panic!("a package with no licence text was accepted");
        };
        assert_eq!(error.to_string(), "No licence text: invented-package 1.2.3");
    }
}
