//! Finds license texts and copyright notices in the source of a crate.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

#[derive(Clone)]
pub struct Text {
    pub source: String,
    pub body: String,
}

#[derive(Default)]
pub struct CrateTexts {
    pub licenses: Vec<Text>,
    pub notices: Vec<Text>,
    /// Comments with a copyright line that is in none of the files above.
    pub comments: Vec<Text>,
    /// Whether a license file in the root directory has a license text. Deeper ones belong to
    /// code the crate copied from elsewhere.
    pub covers_crate: bool,
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid pattern")
}

static LICENSE_FILE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^\.?(un)?(licen[cs]es?|copying)($|[._-])"));
static NOTICE_FILE: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?i)^(notices?|copyright|third[._-]?party.*(notice|licen[cs]e).*)(\.(md|txt))?$")
});
static NOT_A_TEXT: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)\.(rs|py|sh|ya?ml|toml|json|html|css|js)$"));
static SOURCE_FILE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\.(rs|c|cc|h|S|s|asm|inc|inl|pl|proto)$"));
/// Wording of the licenses themselves. A file without it, such as one that only says "MIT",
/// refers to a license and does not contain it.
static GRANT: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)permission is (hereby )?granted|permission to use, copy|redistribution and use|terms and conditions for use|licensed under the apache license|free and unencumbered software|creative commons legal code|mozilla public license version 2\.0|community data license agreement|unicode license v3",
    )
});
static NOT_SHIPPED: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?i)^(tests?|benches|examples|fuzz|coverage|target|\.git|\.github)$|_test\.[a-z]+$")
});
static COMMENT: LazyLock<Regex> = LazyLock::new(|| regex(r"^(//[/!]?|/\*+!?|\*+/|\*|#|;+)"));
static COPYRIGHT: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)^(portions |modifications |some |spdx-filecopyrighttext: |much of .* is )?(copyright\b.*(\d{4}|\(c\)|©|ⓒ|\bby\b|\bthe\b)|©|\(c\)\s*\d{4})",
    )
});
static NOT_A_HOLDER: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)copyright (notice|owner|holder|license|statement|law|assignment|and permission)|[\[{<](yyyy|year)[\]}>]",
    )
});

/// The copyright line without list markers and comment characters, or `None` for other lines.
pub fn copyright_line(line: &str) -> Option<&str> {
    let line = line
        .trim_start_matches(|c: char| c.is_whitespace() || "#*>/;-`".contains(c))
        .trim_end_matches(|c: char| c.is_whitespace() || "*/`".contains(c));
    (COPYRIGHT.is_match(line) && !NOT_A_HOLDER.is_match(line)).then_some(line)
}

fn read(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).replace("\r\n", "\n"))
}

fn walk(dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    let error = |e: std::io::Error| format!("{}: {e}", dir.display());
    let mut entries = fs::read_dir(dir)
        .map_err(error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(error)?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if NOT_SHIPPED.is_match(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let kind = entry.file_type().map_err(error)?;
        if kind.is_dir() {
            walk(&entry.path(), files)?;
        } else if kind.is_file() {
            files.push(entry.path());
        }
    }
    Ok(())
}

/// Runs of comment lines of the same kind that contain a copyright line.
fn copyright_comments(source: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut run: Vec<&str> = Vec::new();
    let mut run_marker = "";
    let mut in_block = false;
    let mut finish = |run: &mut Vec<&str>| {
        if run.iter().any(|line| copyright_line(line).is_some()) {
            found.push(run.join("\n").trim_matches('\n').to_string());
        }
        run.clear();
    };
    for line in source.lines() {
        let line = line.trim();
        let marker = COMMENT.find(line).map_or("", |m| m.as_str());
        let starts_block = !in_block && marker.starts_with("/*");
        if !in_block && (starts_block || marker.is_empty() || marker != run_marker) {
            finish(&mut run);
        }
        if !in_block && marker.is_empty() {
            run_marker = "";
            continue;
        }
        if !in_block {
            run_marker = marker;
        }
        in_block = (in_block || starts_block) && !line.contains("*/");
        let text = line[marker.len()..].trim_end_matches("*/").trim_end();
        run.push(text.strip_prefix(' ').unwrap_or(text));
    }
    finish(&mut run);
    found
}

fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn collect(dir: &Path) -> Result<CrateTexts, String> {
    let mut texts = CrateTexts::default();
    let mut files = Vec::new();
    walk(dir, &mut files)?;
    let mut sources = Vec::new();
    let mut known = Vec::new();
    for path in &files {
        let relative = path.strip_prefix(dir).expect("path is inside dir");
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if SOURCE_FILE.is_match(&name) {
            sources.push(path);
        }
        if NOT_A_TEXT.is_match(&name) {
            continue;
        }
        let parents: Vec<_> = relative.parent().into_iter().flatten().collect();
        let in_license_dir = parents
            .iter()
            .any(|part| LICENSE_FILE.is_match(&part.to_string_lossy()));
        let is_license = in_license_dir || LICENSE_FILE.is_match(&name);
        if !is_license && !NOTICE_FILE.is_match(&name) {
            continue;
        }
        let body = read(path)?.trim_matches('\n').trim_end().to_string();
        if body.trim().is_empty() {
            continue;
        }
        texts.covers_crate |= is_license
            && parents.len() == usize::from(in_license_dir)
            && GRANT.is_match(&squeeze(&body));
        let squeezed = squeeze(&body);
        if known.contains(&squeezed) {
            continue;
        }
        known.push(squeezed);
        let list = if is_license {
            &mut texts.licenses
        } else {
            &mut texts.notices
        };
        list.push(Text {
            source: relative.to_string_lossy().replace('\\', "/"),
            body,
        });
    }

    let covered = |known: &[String], comment: &str| {
        comment.lines().filter_map(copyright_line).all(|line| {
            let line = squeeze(line);
            known.iter().any(|text| text.contains(&line))
        })
    };
    for path in sources {
        for body in copyright_comments(&read(path)?) {
            if covered(&known, &body) {
                continue;
            }
            known.push(squeeze(&body));
            let relative = path.strip_prefix(dir).expect("path is inside dir");
            texts.comments.push(Text {
                source: relative.to_string_lossy().replace('\\', "/"),
                body,
            });
        }
    }
    Ok(texts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copyright_lines() {
        for (line, expected) in [
            (
                "// Copyright 2016 Jane Doe",
                Some("Copyright 2016 Jane Doe"),
            ),
            (
                " * Portions Copyright (c) 2016, Doe */",
                Some("Portions Copyright (c) 2016, Doe"),
            ),
            ("© 2020 Jane Doe", Some("© 2020 Jane Doe")),
            ("Copyright [yyyy] [name of copyright owner]", None),
            ("Copyright (c) <year> <copyright holders>", None),
            (
                "copyright assignment is required to contribute to the project.",
                None,
            ),
            ("the above copyright notice and the 2020 list", None),
        ] {
            assert_eq!(copyright_line(line), expected, "{line}");
        }
    }

    #[test]
    fn a_bare_reference_is_no_license_text() {
        let dir = std::env::temp_dir().join(format!("adc-license-texts-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let covers = |text: &str| {
            fs::write(dir.join("LICENSE"), text).unwrap();
            collect(&dir).unwrap().covers_crate
        };
        let (reference, full) = (
            covers("MIT"),
            covers("MIT License\n\nPermission is hereby\ngranted, free of charge"),
        );
        fs::remove_dir_all(&dir).unwrap();
        assert!(!reference);
        assert!(full);
    }

    #[test]
    fn takes_the_whole_comment_around_a_copyright_line() {
        let source = "//! Crate docs.\n\n// Taken from x:\n// Copyright (c) 2017 Jane Doe\n//\n// Permission is hereby granted\nfn a() {}\n/* Copyright 2018 John Doe\n   All rights reserved. */\n/// '©'\nlet s = \"Copyright 2020 nobody\";\n";
        assert_eq!(
            copyright_comments(source),
            [
                "Taken from x:\nCopyright (c) 2017 Jane Doe\n\nPermission is hereby granted",
                "Copyright 2018 John Doe\nAll rights reserved.",
            ]
        );
    }
}
