// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use crate::{Result, command_output};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

// These packages can be linked into programs by Rust's own library.
const LIBRARY_PACKAGES: &[&str] = &[
    "addr2line",
    "adler2",
    "cfg-if",
    "compiler_builtins",
    "gimli",
    "hashbrown",
    "libc",
    "memchr",
    "miniz_oxide",
    "object",
    "rustc-demangle",
];

const COPYRIGHT_PAGE: &str = "share/doc/rust/COPYRIGHT-library.html";
const UNREADABLE: &str = "Rust's own notices could not be read";

pub fn read() -> Result<Vec<(String, String)>> {
    let sysroot = command_output("rustc", &["--print", "sysroot"])?;
    let path = Path::new(sysroot.trim()).join(COPYRIGHT_PAGE);
    let page = fs::read_to_string(&path).map_err(|error| match error.kind() {
        ErrorKind::NotFound | ErrorKind::IsADirectory => {
            format!("Rust's own notices are missing: {}", path.display())
        }
        _ => format!("{UNREADABLE}: {}: {error}", path.display()),
    })?;
    parse(&page)
}

fn strip_tags(mut html: &str) -> String {
    let mut text = String::new();
    while let Some((before, tag)) = html.split_once('<') {
        let Some((_, after)) = tag.split_once('>') else {
            break;
        };
        text.push_str(before);
        html = after;
    }
    text.push_str(html);
    text
}

fn decode_entities(mut text: &str) -> Result<String> {
    let mut decoded = String::new();
    while let Some((before, entity)) = text.split_once('&') {
        decoded.push_str(before);
        let name_end = entity
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '#'))
            .unwrap_or(entity.len());
        let (name, tail) = entity.split_at(name_end);
        let Some(after) = tail.strip_prefix(';') else {
            return Err(format!("Unterminated HTML entity: &{name}").into());
        };
        decoded.push(match name {
            "#34" | "quot" => '"',
            "#39" | "apos" => '\'',
            "#60" | "lt" => '<',
            "#62" | "gt" => '>',
            "#38" | "amp" => '&',
            _ => return Err(format!("Unknown HTML entity: &{name};").into()),
        });
        text = after;
    }
    decoded.push_str(text);
    Ok(decoded)
}

fn parse(page: &str) -> Result<Vec<(String, String)>> {
    let page = page.replace("\r\n", "\n").replace('\r', "\n");
    let mut sections = page.split("<h3>");
    decode_entities(&strip_tags(sections.next().unwrap_or_default()))?;
    let mut entries = Vec::new();
    for section in sections {
        let (heading, body) = section
            .split_once("</h3>")
            .ok_or_else(|| format!("{UNREADABLE}: missing </h3>"))?;
        let name: String = decode_entities(&strip_tags(heading))?
            .chars()
            .filter(|c| c.is_alphanumeric() || "_.+-".contains(*c))
            .collect();
        let body = decode_entities(&strip_tags(body))?;
        if let Some((package, _)) = name.rsplit_once('-')
            && LIBRARY_PACKAGES.contains(&package)
        {
            let mut notice = String::new();
            for line in body.lines() {
                let line = line.trim_end_matches([' ', '\t']);
                if !line.is_empty() || !notice.ends_with("\n\n") {
                    notice.push_str(line);
                    notice.push('\n');
                }
            }
            entries.push((name, notice.trim().to_owned()));
        }
    }
    if entries.is_empty() {
        return Err(format!("{UNREADABLE}.").into());
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_library_sections_in_page_order() {
        let page = "\
            <h3>📦 unrelated-1.0.0</h3><p>Other notice</p>\n\
            <h3>📦 rustc-demangle-0.1.0</h3><p><b>Notice:</b> &#60;one&#62; </p>\n \t\n\n\
            <pre>Keep this line.</pre>\n\
            <h3>📦 cfg-if-1.0.0</h3><p>Second notice</p>";
        assert_eq!(
            parse(page).unwrap(),
            [
                (
                    "rustc-demangle-0.1.0".into(),
                    "Notice: <one>\n\nKeep this line.".into()
                ),
                ("cfg-if-1.0.0".into(), "Second notice".into()),
            ]
        );
        assert_eq!(
            parse("<p>No package headings</p>").unwrap_err().to_string(),
            "Rust's own notices could not be read."
        );
    }

    #[test]
    fn decodes_known_entities_and_reports_unknown_entities() {
        assert_eq!(
            decode_entities("&#34;&#39;&lt;&#62;&amp;").unwrap(),
            "\"'<>&"
        );
        let page = "<h3>unrelated-1.0.0</h3><p>&invented;</p>";
        assert_eq!(
            parse(page).unwrap_err().to_string(),
            "Unknown HTML entity: &invented;"
        );
    }
}
