// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! What the closed box of a Mac allows, and the folders that belong to it alone.

use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs::{self, DirBuilder},
    io::{self, Write as _},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, symlink},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use super::{Mount, ReviewMask};
use crate::model::unique;

pub(super) const SYSTEM: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/System/Library",
    "/System/Cryptexes",
    "/Library/Apple",
    "/Library/Developer",
    "/Library/Frameworks",
    "/opt/homebrew",
    "/private/etc/bashrc",
    "/private/etc/group",
    "/private/etc/localtime",
    "/private/etc/passwd",
    "/private/etc/profile",
    "/private/etc/protocols",
    "/private/etc/services",
    "/private/etc/shells",
    "/private/etc/ssl",
    "/private/var/db/dyld",
    "/private/var/db/timezone",
    "/private/var/db/xcode_select_link",
    "/private/var/select",
];
/// The data of servers that the person installed, such as a database.
pub(super) const HIDDEN: &[&str] = &["/opt/homebrew/var", "/usr/local/var"];
/// Links of the system, on the way to the real place.
pub(super) const LINKS: &[&str] = &["/etc", "/tmp", "/var"];
/// In the place of a box: what it may change, and the file with its rules.
const OWN: [&str; 2] = ["home", "tmp"];
pub(super) const FILE: &str = "rules.sb";
/// An empty folder beside the home, closed to the box and to nobody else. Both are folders with a
/// new name each time, so rules that know neither of them say the same about both: see `end`.
pub(super) const CLOSED: &str = "closed";
/// What a command runs inside, for `shell::FRAME`. The box may read it and never change it.
pub(super) const FRAME: &str = "frame";
/// A folder with programs of ours that come before those of the system. The same holds for it.
pub(super) const PROGRAMS: &str = "programs";
/// Without a place, and also with -t, Apple's mktemp makes its file in the folder that all
/// programs of a person share, and never looks at TMPDIR. That folder is closed to the box. So this
/// one names the place, which is the box's own. A call that names one itself goes on as it is; with
/// -t and a template Apple's makes a file for each, and so both stand in the call here.
const MKTEMP: &str = r#"#!/bin/sh
flags= prefix=tmp prefixed=
while getopts :dqut:-: option; do
    case $option in
    d | q | u) flags="$flags -$option" ;;
    t) prefix=$OPTARG prefixed=yes ;;
    -)
        case $OPTARG in
        directory) flags="$flags -d" ;;
        quiet) flags="$flags -q" ;;
        dry-run) flags="$flags -u" ;;
        *) exec /usr/bin/mktemp "$@" ;;
        esac
        ;;
    *) exec /usr/bin/mktemp "$@" ;;
    esac
done
if [ -z "$prefixed" ] && [ "$OPTIND" -le $# ]; then exec /usr/bin/mktemp "$@"; fi
shift $((OPTIND - 1))
exec /usr/bin/mktemp $flags "${TMPDIR:-/tmp}/$prefix.XXXXXXXXXX" "$@"
"#;

/// Beside the files. No network and no socket, no program outside the box, no service of the
/// system that starts something or knows a secret. Not the terminal either: what is typed there runs
/// outside.
const RULES: &str = r#"(version 1)
(deny default)
(allow process-fork process-exec)
(allow process-info* signal (target same-sandbox))
(allow sysctl-read
  (sysctl-name-prefix "hw.") (sysctl-name-prefix "machdep.cpu.") (sysctl-name-prefix "vm.")
  (sysctl-name "kern.argmax") (sysctl-name "kern.boottime") (sysctl-name "kern.hostname")
  (sysctl-name "kern.maxfilesperproc") (sysctl-name "kern.maxproc") (sysctl-name "kern.maxprocperuid")
  (sysctl-name "kern.ngroups") (sysctl-name "kern.osproductversion") (sysctl-name "kern.osrelease")
  (sysctl-name "kern.ostype") (sysctl-name "kern.osvariant_status") (sysctl-name "kern.osversion")
  (sysctl-name "kern.secure_kernel") (sysctl-name "kern.usrstack64") (sysctl-name "kern.version")
  (sysctl-name "sysctl.proc_cputype"))
(allow mach-lookup
  (global-name "com.apple.system.opendirectoryd.libinfo")
  (global-name "com.apple.system.opendirectoryd.membership")
  (global-name "com.apple.system.logger")
  (global-name "com.apple.system.notification_center"))
(allow ipc-posix-sem)
(allow ipc-posix-shm-read* (ipc-posix-name "apple.shm.notification_center"))
(allow file-read* (literal "/") (literal "/dev/random") (literal "/dev/urandom"))
(allow file-read* file-write-data file-ioctl
  (literal "/dev/null") (literal "/dev/zero") (literal "/dev/dtracehelper"))
(allow file-read* file-write-data (subpath "/dev/fd"))
(allow pseudo-tty)
(allow file-read* file-write* file-ioctl (literal "/dev/ptmx"))
(allow file-read* file-write* file-ioctl
  (require-all (regex #"^/dev/ttys[0-9]+") (extension "com.apple.sandbox.pty")))
"#;

/// All rules of the box that has this place for itself.
pub(super) fn rules(
    folder: &Path,
    mounts: &[Mount],
    place: &Path,
    review_masks: &[ReviewMask],
) -> Result<String, String> {
    rules_with_order(folder, mounts, place, review_masks, &[], &[])
}

pub(super) fn rules_with_order(
    folder: &Path,
    mounts: &[Mount],
    place: &Path,
    review_masks: &[ReviewMask],
    order_masks: &[ReviewMask],
    allowed: &[PathBuf],
) -> Result<String, String> {
    const PRIVATE_LINK: &str = "private-link";
    let private = OWN.map(|name| place.join(name));
    let mut rules = RULES.to_owned();
    let mut rule = |what: &str, how: &str, path: &Path| -> Result<(), String> {
        let path = quoted(path)?;
        if how == PRIVATE_LINK {
            writeln!(
                rules,
                "({what} (require-all (subpath {path}) \
                 (require-any (require-not (literal {path})) (require-not (vnode-type SYMLINK)))))"
            )
        } else {
            writeln!(rules, "({what} ({how} {path}))")
        }
        .map_err(|error| error.to_string())
    };
    for link in LINKS.iter().chain(SYSTEM) {
        rule("allow file-read*", "literal", Path::new(link))?;
    }
    let seen = mounts.iter().map(|mount| &mount.source).chain(&private);
    // The way there: whether a folder exists, not what is in it.
    let mut ways: BTreeSet<_> = seen
        .flat_map(|path| path.ancestors().skip(1).map(Path::to_owned))
        .collect();
    // And where a link leads, on the way of a place that was named by one.
    ways.extend(mounts.iter().flat_map(|mount| mount.ways.iter().cloned()));
    for way in &ways {
        rule("allow file-read-metadata", "literal", way)?;
    }
    for place in &private {
        rule("allow file-read* file-write*", "subpath", place)?;
    }
    // The last rule that fits counts, and what lies deeper comes later.
    let mut fixed = Vec::new();
    for mount in mounts {
        if mount.writable {
            rule("allow file-read* file-write*", "subpath", &mount.source)?;
        } else {
            rule("allow file-read*", "subpath", &mount.source)?;
            if mount.installed || mount.chat_output || mount.source.starts_with(folder) {
                rule("deny file-write* file-link", "subpath", &mount.source)?;
                if mount.source.starts_with(folder) {
                    fixed.push(&mount.source);
                }
            }
        }
    }
    for place in HIDDEN {
        rule("deny file-read*", "subpath", Path::new(place))?;
    }
    for mask in review_masks {
        let how = if mask.directory { "subpath" } else { "literal" };
        rule("deny file-read*", how, &mask.path)?;
    }
    for mask in order_masks {
        let how = if mask.private_link {
            PRIVATE_LINK
        } else if mask.directory {
            "subpath"
        } else {
            "literal"
        };
        rule("deny file-read* file-write* file-link", how, &mask.path)?;
        fixed.push(&mask.path);
    }
    for path in allowed {
        for parent in path.ancestors().skip(1).take_while(|path| *path != folder) {
            rule("allow file-read-metadata", "literal", parent)?;
        }
        rule("allow file-read*", "literal", path)?;
        rule("deny file-write* file-link", "literal", path)?;
        fixed.push(path);
    }
    // Under another name it would be another path. So the folders above it stay where they are.
    let above = fixed.iter().flat_map(|place| place.ancestors().skip(1));
    let above: BTreeSet<_> = above.filter(|place| place.starts_with(folder)).collect();
    let own = private.iter().map(PathBuf::as_path);
    for place in above.into_iter().chain([folder]).chain(own) {
        rule("deny file-write-unlink", "literal", place)?;
    }
    rule("allow file-read*", "literal", &place.join(FRAME))?;
    rule("allow file-read*", "subpath", &place.join(PROGRAMS))?;
    // Who may read `CLOSED` is not of this box: see `end`. So the last word on it, also when a folder
    // that was named with --read holds it.
    rule("deny file-read*", "literal", &place.join(FILE))?;
    rule("deny file-read*", "subpath", &place.join(CLOSED))?;
    rules.push_str("(deny file-write-mount file-write-umount)\n");
    Ok(rules)
}

/// A Mac keeps HOME in the box's own folder. The installed tools can be found there too.
pub(super) fn home_tools(home: &Path, mounts: &[Mount]) -> io::Result<()> {
    for mount in mounts {
        if let Some(name) = &mount.home_name {
            let at = home.join(name);
            if let Some(parent) = at.parent() {
                fs::create_dir_all(parent)?;
            }
            symlink(&mount.source, at)?;
        }
    }
    Ok(())
}

/// A path as a word of the rules, in short pieces: a long one may be cut.
fn quoted(path: &Path) -> Result<String, String> {
    let text = path
        .to_str()
        .filter(|text| !text.contains('\0'))
        .ok_or_else(|| {
            format!(
                "{} has a name that is not text, so it cannot be protected.",
                path.display()
            )
        })?;
    let mut pieces = vec![String::new()];
    for letter in text.chars() {
        if pieces.last().is_some_and(|piece| piece.len() > 100) {
            pieces.push(String::new());
        }
        if let Some(piece) = pieces.last_mut() {
            if matches!(letter, '"' | '\\') {
                piece.push('\\');
            }
            piece.push(letter);
        }
    }
    let pieces: Vec<_> = pieces.iter().map(|piece| format!("\"{piece}\"")).collect();
    Ok(match pieces.as_slice() {
        [piece] => piece.clone(),
        pieces => format!("(string-append {})", pieces.join(" ")),
    })
}

/// Give the box an empty home folder and an empty folder for temporary files, as every box on Linux
/// has them. What was in them is out of its reach at once, whether or not it can be deleted.
pub(super) fn empty(place: &Path) -> io::Result<()> {
    for name in OWN {
        let own = place.join(name);
        let old = place.join(format!("{name}-{}", unique()));
        match fs::rename(&own, &old) {
            Ok(()) => {
                let _ = crate::fusion::copy::remove_folder(&old);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        DirBuilder::new().mode(0o700).create(own)?;
    }
    Ok(())
}

/// Put the programs of ours into the place of a box.
pub(super) fn put_programs(place: &Path) -> io::Result<()> {
    let programs = place.join(PROGRAMS);
    DirBuilder::new().mode(0o700).create(&programs)?;
    let mut made = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(programs.join("mktemp"))?;
    made.write_all(MKTEMP.as_bytes())
}

/// Whether a program is in this box: `CLOSED` is closed to it and the home beside it is open.
/// The closed one comes first. A program that goes into a box of its own in between would otherwise
/// tell from outside that all is open, and from inside that all is closed, and be ended with ours.
pub(super) fn is_ours(
    closed_is_closed: impl FnOnce() -> bool,
    home_is_open: impl FnOnce() -> bool,
) -> bool {
    closed_is_closed() && home_is_open()
}

/// Look until several looks in a row find nothing, or the time is over: a program that starts
/// another one and ends can slip through a single look.
pub(super) fn until_nothing_is_left(over: Instant, mut look: impl FnMut() -> bool) {
    let mut quiet = 0;
    while quiet < 5 && Instant::now() < over {
        quiet = if look() { 0 } else { quiet + 1 };
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn order_rules_keep_private_paths_fixed_and_allow_one_file_inside() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let mounts = [Mount::new(&folder, folder.clone(), true).unwrap()];
        let parent = folder.join("somewhere");
        let private = parent.join(".private");
        let file = private.join("allowed");
        let box_dir = folder.join("box");
        let masks = [ReviewMask {
            path: private.clone(),
            directory: true,
            private_link: false,
        }];
        let profile = rules_with_order(
            &folder,
            &mounts,
            &box_dir,
            &[],
            &masks,
            std::slice::from_ref(&file),
        )
        .unwrap();
        let line = |operation, how, path: &Path| {
            format!("({operation} ({how} {}))", quoted(path).unwrap())
        };
        let hides = line("deny file-read* file-write* file-link", "subpath", &private);
        let grants = line("allow file-read*", "literal", &file);
        assert!(profile.find(&hides).unwrap() < profile.find(&grants).unwrap());
        assert!(profile.contains(&line("deny file-write* file-link", "literal", &file)));
        assert!(profile.contains(&line("deny file-write-unlink", "literal", &parent)));
    }

    #[test]
    fn order_rules_deny_a_private_link_place_only_for_replacements() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let path = folder.join(".env");
        let mounts = [Mount::new(&folder, folder.clone(), true).unwrap()];
        let masks = [ReviewMask {
            path: path.clone(),
            directory: true,
            private_link: true,
        }];
        let rules =
            rules_with_order(&folder, &mounts, &folder.join("box"), &[], &masks, &[]).unwrap();
        let path = quoted(&path).unwrap();
        assert!(rules.contains(&format!(
            "(deny file-read* file-write* file-link (require-all (subpath {path}) \
             (require-any (require-not (literal {path})) (require-not (vnode-type SYMLINK)))))\n"
        )));
        assert!(!rules.contains(&format!(
            "(deny file-read* file-write* file-link (subpath {path}))"
        )));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_mac_box_reads_the_link_and_denies_replacements_under_the_same_rules() {
        use crate::sandbox::{OrderSecrets, Place, Sandbox};
        use std::{
            io::{BufRead, BufReader, Write},
            process::Stdio,
            sync::Arc,
        };

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let folder = root.join("project");
        fs::create_dir(&folder).unwrap();
        let target = root.join("outside");
        fs::write(&target, "outside\n").unwrap();
        let path = folder.join(".env");
        symlink(&target, &path).unwrap();
        let read = [Place::named(&target).unwrap()];
        let secrets = Arc::new(
            OrderSecrets::scan(
                &folder,
                &[],
                Instant::now() + Duration::from_secs(30),
                &|| false,
            )
            .unwrap(),
        );
        let sandbox = Sandbox::new(&folder, &read, vec![], &|| false)
            .unwrap()
            .hiding(Some(secrets), true)
            .unwrap();
        let mut child = sandbox
            .command(&sandbox.launcher().unwrap())
            .unwrap()
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut cat = |name: &str| {
            writeln!(
                input,
                "said=$(/bin/cat {name} 2>&1); printf '%s %s\\n' \"$?\" \"$said\""
            )
            .unwrap();
            output.next().unwrap().unwrap()
        };
        assert_eq!(cat(".env"), "0 outside");
        let mut denied = |name: &str| {
            let line = cat(name);
            assert!(
                line == format!("1 cat: {name}: Operation not permitted")
                    || line == format!("1 cat: {name}: Permission denied"),
                "{line}"
            );
        };
        fs::remove_file(&path).unwrap();
        fs::write(&path, "replacement\n").unwrap();
        denied(".env");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("inside"), "replacement\n").unwrap();
        denied(".env/inside");
        drop(input);
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn reviewer_rules_deny_reads_after_allowing_the_project() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let mounts = [Mount::new(&folder, folder.clone(), false).unwrap()];
        let masks = [
            ReviewMask {
                path: folder.join(".env"),
                directory: false,
                private_link: false,
            },
            ReviewMask {
                path: folder.join(".private"),
                directory: true,
                private_link: false,
            },
        ];
        let rules = rules(&folder, &mounts, &folder.join("box"), &masks).unwrap();
        let allow = format!("(allow file-read* (subpath {}))", quoted(&folder).unwrap());
        let after_allow = rules.split_once(&allow).unwrap().1;
        assert!(after_allow.contains(&format!(
            "(deny file-read* (literal {}))",
            quoted(&masks[0].path).unwrap()
        )));
        assert!(after_allow.contains(&format!(
            "(deny file-read* (subpath {}))",
            quoted(&masks[1].path).unwrap()
        )));
    }

    #[test]
    fn a_program_that_enters_a_box_of_its_own_meanwhile_is_not_ended() {
        for before in 0..3 {
            let asked = std::cell::Cell::new(0);
            // From outside every file is open, in another box every file of ours is closed.
            let open = || asked.replace(asked.get() + 1) < before;
            assert!(
                !is_ours(|| !open(), open),
                "{before} questions from outside"
            );
        }
        assert!(is_ours(|| true, || true));
    }

    #[test]
    fn mktemp_makes_its_files_in_the_place_of_the_box_and_leaves_a_named_place_alone() {
        let temp = tempfile::tempdir().unwrap();
        let place = temp.path();
        let own = place.join("own place");
        fs::create_dir(&own).unwrap();
        put_programs(place).unwrap();
        let run = |arguments: &[&str]| {
            let output = Command::new(place.join(PROGRAMS).join("mktemp"))
                .args(arguments)
                .current_dir(place)
                .env("TMPDIR", &own)
                .output()
                .unwrap();
            let said = String::from_utf8(output.stdout).unwrap();
            (output.status.success(), said.trim_end().to_owned())
        };
        for (arguments, folder, name) in [
            (&[][..], false, "tmp."),
            (&["-d"], true, "tmp."),
            (&["--directory"], true, "tmp."),
            (&["-t", "one two"], false, "one two."),
            (&["-qdt", "one"], true, "one."),
            (&["-d", "-tone"], true, "one."),
        ] {
            let (ok, said) = run(arguments);
            let made = Path::new(&said);
            assert!(ok && made.is_dir() == folder, "{arguments:?}: {said}");
            assert_eq!(made.parent(), Some(&*own), "{arguments:?}");
            let made = made.file_name().unwrap().to_str().unwrap();
            assert!(made.starts_with(name), "{arguments:?}: {made}");
        }
        let (ok, said) = run(&["-u"]);
        assert!(ok && Path::new(&said).starts_with(&own) && !Path::new(&said).exists());
        // A place that the call names itself, and what this one does not know.
        assert!(place.join(run(&["here.XXXXXX"]).1).is_file());
        assert!(place.join(run(&["-d", "--", "here.XXXXXX"]).1).is_dir());
        let named = run(&["-p", place.to_str().unwrap(), "there.XXXXXX"]).1;
        assert_eq!(Path::new(&named).parent(), Some(place));
        assert!(!run(&["--no-such-word"]).0);
    }

    #[test]
    fn the_rules_leave_out_the_terminal_and_protect_what_a_box_is_known_by() {
        let temp = tempfile::tempdir().unwrap();
        let around = temp.path().canonicalize().unwrap();
        let (folder, place) = (around.join("project"), around.join("nuvo-1"));
        fs::create_dir(&folder).unwrap();
        // As with `--read "$TMPDIR"`: the box may read the folder that its own place is in.
        let mounts = [
            Mount::new(&around, around.clone(), false).unwrap(),
            Mount::new(&folder, folder.clone(), true).unwrap(),
        ];
        let rules = rules(&folder, &mounts, &place, &[]).unwrap();
        assert!(!rules.contains("\"/dev/tty\""));
        let at = |what: &str, path: &Path| {
            let rule = format!("({what} {}))\n", quoted(path).unwrap());
            rules
                .find(&rule)
                .unwrap_or_else(|| panic!("{rule} is not in {rules}"))
        };
        // The last rule that fits counts.
        let shown = at("allow file-read* (subpath", &around);
        assert!(shown < at("deny file-read* (literal", &place.join(FILE)));
        assert!(shown < at("deny file-read* (subpath", &place.join(CLOSED)));
        // The frame of a command may be read, and lies outside what the box may change.
        at("allow file-read* (literal", &place.join(FRAME));
        at("allow file-read* (subpath", &place.join(PROGRAMS));
        assert!(!OWN.iter().any(|name| [FRAME, PROGRAMS].contains(name)));
        for own in OWN.map(|name| place.join(name)) {
            let changed = at("allow file-read* file-write* (subpath", &own);
            assert!(changed < at("deny file-write-unlink (literal", &own));
        }
        for hidden in HIDDEN {
            at("deny file-read* (subpath", Path::new(hidden));
        }
    }

    #[test]
    fn a_link_on_the_way_is_named_by_the_real_folder_it_lies_in() {
        use crate::sandbox::{Place, Sandbox};
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let top = temp.path().canonicalize().unwrap();
        fs::create_dir_all(top.join("disk/registry")).unwrap();
        fs::create_dir_all(top.join("real/project")).unwrap();
        symlink(top.join("disk"), top.join("real/cargo")).unwrap();
        // As `/var` on a Mac, which is a link to `/private/var`.
        symlink(top.join("real"), top.join("var")).unwrap();
        let place = Place::named(&top.join("var/cargo/registry")).unwrap();
        // Somebody changes a link after that: the box still knows only the old way.
        fs::create_dir_all(top.join("secret/registry")).unwrap();
        fs::remove_file(top.join("var")).unwrap();
        symlink(top.join("secret"), top.join("var")).unwrap();
        let folder = top.join("real/project");
        let sandbox = Sandbox::new(&folder, &[place], Vec::new(), &|| false).unwrap();
        let rules = rules(&folder, &sandbox.mounts, &top.join("nuvo-1"), &[]).unwrap();
        for link in ["var", "real/cargo"] {
            let link = quoted(&top.join(link)).unwrap();
            let rule = format!("(allow file-read-metadata (literal {link}))");
            assert!(rules.contains(&rule), "{rule} is not in {rules}");
        }
        assert!(!rules.contains("secret"), "{rules}");
    }

    #[test]
    fn the_rules_of_a_copy_only_open_the_installation() {
        use crate::sandbox::copy_tests::{fixture, prepare};
        let (temp, home, project, staged) = fixture();
        let registry = home.join(".cargo/registry");
        let place = temp.path().join("box");
        fs::create_dir(&place).unwrap();
        fs::create_dir_all(&registry).unwrap();
        let private = home.join(".cargo/credentials.toml");
        fs::write(&private, "fixture").unwrap();
        let sandbox = prepare(&home, &project, &staged);
        let rules = rules(&sandbox.folder, &sandbox.mounts, &place, &[]).unwrap();
        let has = |what: &str, how: &str, path: &Path| {
            rules.contains(&format!("({what} ({how} {}))\n", quoted(path).unwrap()))
        };
        assert!(has("allow file-read*", "subpath", &registry));
        assert!(has("deny file-write* file-link", "subpath", &registry));
        assert!(!has("allow file-read*", "literal", &private));
        assert!(has("allow file-read-metadata", "literal", &home));
        assert!(!has("allow file-read*", "subpath", &home));
        assert!(!has("allow file-read* file-write*", "subpath", &home));
        empty(&place).unwrap();
        home_tools(&place.join("home"), &sandbox.mounts).unwrap();
        assert_eq!(
            fs::read_link(place.join("home/.cargo/registry")).unwrap(),
            registry
        );
        assert!(!place.join("home/project").exists());
    }

    #[test]
    fn a_new_box_finds_nothing_of_the_last_one() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir().unwrap();
        let place = temp.path().join("box");
        let other = temp.path().join("other");
        for folder in [&place, &other] {
            fs::create_dir(folder).unwrap();
        }
        fs::write(other.join("kept"), "kept").unwrap();
        empty(&place).unwrap();
        fs::create_dir_all(place.join("home/.cargo/fixed")).unwrap();
        fs::write(place.join("home/.cargo/config.toml"), "runner").unwrap();
        fs::write(place.join("home/.cargo/fixed/file"), "x").unwrap();
        let mode = |mode| fs::Permissions::from_mode(mode);
        // This cannot be deleted at once, and a link is no way out.
        fs::set_permissions(place.join("home/.cargo/fixed"), mode(0o500)).unwrap();
        fs::remove_dir(place.join("tmp")).unwrap();
        symlink(&other, place.join("tmp")).unwrap();
        empty(&place).unwrap();
        for own in OWN.map(|name| place.join(name)) {
            let info = own.symlink_metadata().unwrap();
            assert!(info.is_dir() && info.permissions().mode() & 0o777 == 0o700);
            assert_eq!(fs::read_dir(own).unwrap().count(), 0);
        }
        assert_eq!(fs::read_to_string(other.join("kept")).unwrap(), "kept");
        for left in fs::read_dir(&place).unwrap().flatten() {
            let _ = fs::set_permissions(left.path().join(".cargo/fixed"), mode(0o700));
        }
    }

    #[test]
    fn one_look_that_finds_nothing_is_not_the_last() {
        let soon = Instant::now() + Duration::from_secs(60);
        let mut found = [true, false, false, true, false].into_iter();
        let mut looks = 0;
        until_nothing_is_left(soon, || {
            looks += 1;
            found.next().unwrap_or(false)
        });
        assert_eq!(looks, 4 + 5);
        until_nothing_is_left(Instant::now(), || panic!("the time is over"));
    }
}
