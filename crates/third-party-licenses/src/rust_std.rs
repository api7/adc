//! The Rust standard library, which every binary contains. Its notices come with the toolchain.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use regex::Regex;

use crate::Entry;
use crate::exceptions::{LIBUNWIND, MUSL, MUSL_VERSION};
use crate::texts::Text;

/// Libraries that live in the rust-lang/rust repository. The section about in-tree files covers them.
const IN_TREE: &[&str] = &[
    "alloc",
    "compiler_builtins",
    "core",
    "panic_abort",
    "panic_unwind",
    "proc_macro",
    "profiler_builtins",
    "rustc_std_workspace_alloc",
    "rustc_std_workspace_core",
    "rustc_std_workspace_std",
    "std",
    "std_detect",
    "sysroot",
    "test",
    "unwind",
];

fn html_to_text(html: &str) -> String {
    let tags = Regex::new(r"<[^>]*>").expect("valid pattern");
    let text = tags
        .replace_all(html, "")
        .replace("&#34;", "\"")
        .replace("&#39;", "'")
        .replace("&#60;", "<")
        .replace("&#62;", ">")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#38;", "&")
        .replace("&amp;", "&");
    text.trim_matches('\n').trim_end().to_string()
}

/// Drops indentation and repeated blank lines, which only come from the HTML template.
fn compact(text: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in text.lines().map(str::trim) {
        if !line.is_empty() || lines.last().is_some_and(|last| !last.is_empty()) {
            lines.push(line);
        }
    }
    lines.join("\n").trim_end().to_string()
}

/// The libraries and versions in the source paths of a library file. Other text often follows
/// the version without a separator, so digits of it can end up in the version.
fn source_paths(rlib: &[u8]) -> Vec<(String, String)> {
    let path = regex::bytes::Regex::new(
        r"(?-u)[/\\](?:registry[/\\](?:src[/\\])?[^/\\\x00]{1,64}|rust[/\\]deps)[/\\]([A-Za-z0-9_-]+?)-(\d+\.\d+\.\d+)",
    )
    .expect("valid pattern");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    path.captures_iter(rlib)
        .map(|c| (text(&c[1]).replace('-', "_"), text(&c[2])))
        .collect()
}

/// The entries for the versions in `paths`, or all of them when no path is known. The notices
/// of some Rust releases lack the linked version. The text of another version stands in then.
fn linked_versions(
    library: &str,
    entries: Vec<Entry>,
    paths: &BTreeSet<(String, String)>,
) -> Vec<Entry> {
    let found: Vec<&str> = paths
        .iter()
        .filter(|(name, _)| name == library)
        .map(|(_, version)| version.as_str())
        .collect();
    if found.is_empty() {
        return entries;
    }
    let newest = entries.iter().max_by_key(|entry| {
        entry
            .version
            .split(['.', '-', '+'])
            .map(|part| part.parse().unwrap_or(0))
            .collect::<Vec<u64>>()
    });
    found
        .iter()
        // 1.0.12 is 1.0.1 with a digit of the text behind it when both occur.
        .filter(|version| {
            !found
                .iter()
                .any(|other| other != *version && version.starts_with(other))
        })
        .filter_map(|version| {
            if let Some(entry) = entries.iter().find(|entry| entry.version == *version) {
                return Some(entry.clone());
            }
            let mut entry = newest?.clone();
            for text in &mut entry.licenses {
                text.source += &format!("; license text from {} {}", entry.name, entry.version);
            }
            entry.version = version.to_string();
            Some(entry)
        })
        .collect()
}

/// The entries of all versions of `library` in one of the COPYRIGHT files of the toolchain.
fn dependency_entries(html: &str, library: &str, rust: &str) -> Vec<Entry> {
    let title = Regex::new(r"^\S+ ([A-Za-z0-9_-]+?)-(\d[^<]*)</h3>").expect("valid pattern");
    let field = |block: &str, name: &str| {
        Regex::new(&format!(r"<b>{name}:</b>([^\n]*)</p>"))
            .expect("valid pattern")
            .captures(block)
            .map(|c| html_to_text(&c[1]).trim().to_string())
    };
    let notice = Regex::new(r"(?s)<summary><code>(.*?)</code></summary>\s*<pre>(.*?)</pre>")
        .expect("valid pattern");
    html.split("<h3>")
        .skip(1)
        .filter_map(|block| {
            let title = title.captures(block)?;
            if title[1].replace('-', "_") != library {
                return None;
            }
            Some(Entry {
                name: title[1].to_string(),
                version: title[2].to_string(),
                license: field(block, "License").unwrap_or_default(),
                inside: Some(format!("Rust standard library {rust}")),
                authors: field(block, "Authors").unwrap_or_default(),
                licenses: notice
                    .captures_iter(block)
                    .map(|c| Text {
                        source: html_to_text(&c[1]),
                        body: html_to_text(&c[2]),
                    })
                    .collect(),
                ..Entry::default()
            })
        })
        .collect()
}

pub fn entries(sysroot: &Path, target: &str, rust: &str, llvm: &str) -> Result<Vec<Entry>, String> {
    let read =
        |path: &Path| fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()));
    let docs = sysroot.join("share/doc/rust");
    let library = read(&docs.join("COPYRIGHT-library.html"))?;
    let toolchain = read(&docs.join("COPYRIGHT.html"))?;

    let (in_tree, _) = library
        .split_once("<h2 id=\"out-of-tree-dependencies\">")
        .ok_or("COPYRIGHT-library.html has no section about out-of-tree dependencies")?;
    let (_, in_tree) = in_tree
        .split_once("<h2 id=\"longer-version\">")
        .ok_or("COPYRIGHT-library.html has no introduction")?;
    let in_tree = compact(&html_to_text(in_tree));
    let mut licenses = vec![Text {
        source: "COPYRIGHT-library.html of the Rust toolchain".into(),
        body: in_tree.clone(),
    }];
    let mut names = fs::read_dir(docs.join("licenses"))
        .map_err(|e| format!("{}: {e}", docs.display()))?
        .map(|entry| entry.map(|e| e.path()).map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    names.sort();
    for path in names {
        let id = path.file_stem().unwrap_or_default().to_string_lossy();
        if in_tree.contains(id.as_ref()) {
            licenses.push(Text {
                source: format!("{id} from the Rust toolchain"),
                body: read(&path)?.trim_end().to_string(),
            });
        }
    }
    let mut entries = vec![Entry {
        name: "Rust standard library".into(),
        version: rust.into(),
        license: "MIT OR Apache-2.0".into(),
        authors: "The Rust Project Developers (see https://thanks.rust-lang.org)".into(),
        licenses,
        ..Entry::default()
    }];

    let libraries_dir = sysroot.join("lib/rustlib").join(target).join("lib");
    let mut libraries = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for file in fs::read_dir(&libraries_dir)
        .map_err(|e| format!("{}: {e}. Is the target installed?", libraries_dir.display()))?
    {
        let file = file.map_err(|e| e.to_string())?;
        let name = file.file_name();
        if let Some((name, _)) = name
            .to_string_lossy()
            .strip_suffix(".rlib")
            .and_then(|name| name.strip_prefix("lib")?.rsplit_once('-'))
        {
            libraries.insert(name.to_string());
            let bytes =
                fs::read(file.path()).map_err(|e| format!("{}: {e}", file.path().display()))?;
            paths.extend(source_paths(&bytes));
        }
    }
    if !libraries.contains("std") {
        return Err(format!("{} has no std", libraries_dir.display()));
    }
    for name in libraries {
        if IN_TREE.contains(&name.as_str()) {
            continue;
        }
        // The notices of the library do not always have the version that is linked, those of
        // the whole toolchain have it more often.
        let mut found = dependency_entries(&library, &name, rust);
        if found.is_empty() || paths.iter().any(|(library, _)| *library == name) {
            for entry in dependency_entries(&toolchain, &name, rust) {
                if !found.iter().any(|known| known.version == entry.version) {
                    found.push(entry);
                }
            }
        }
        let found = linked_versions(&name, found, &paths);
        if found.is_empty() {
            return Err(format!(
                "{name} is part of the standard library, but the toolchain has no notice for it"
            ));
        }
        entries.extend(found);
    }

    if target.ends_with("musl") {
        let libc = libraries_dir.join("self-contained/libc.a");
        let bytes = fs::read(&libc).map_err(|e| format!("{}: {e}", libc.display()))?;
        let version = format!("\0{MUSL_VERSION}\0");
        if !bytes
            .windows(version.len())
            .any(|w| w == version.as_bytes())
        {
            return Err(format!(
                "{} is not musl {MUSL_VERSION}; update texts/musl.txt and MUSL_VERSION",
                libc.display()
            ));
        }
        entries.push(Entry {
            name: "musl".into(),
            version: MUSL_VERSION.into(),
            license: "MIT".into(),
            licenses: vec![Text {
                source: format!("COPYRIGHT of musl {MUSL_VERSION}"),
                body: MUSL.trim_end().into(),
            }],
            ..Entry::default()
        });
        let unwind = libraries_dir.join("self-contained/libunwind.a");
        if !unwind.exists() {
            return Err(format!(
                "{} is gone; check what the target links instead of LLVM libunwind",
                unwind.display()
            ));
        }
        entries.push(Entry {
            name: "LLVM libunwind".into(),
            version: llvm.into(),
            license: "Apache-2.0 WITH LLVM-exception".into(),
            inside: Some(format!("Rust standard library {rust}")),
            licenses: vec![Text {
                source: "https://github.com/llvm/llvm-project/blob/main/libunwind/LICENSE.TXT"
                    .into(),
                body: LIBUNWIND.trim_end().into(),
            }],
            ..Entry::default()
        });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_dependencies_from_the_toolchain_notices() {
        let html = "<h3>📦 rustc-demangle-0.1.28</h3>\n<p><b>Authors:</b> A &#60;a@b.c&#62;</p>\n<p><b>License:</b> MIT OR Apache-2.0</p>\n<details><summary><code>LICENSE-MIT</code></summary>\n<pre>\nCopyright (c) 2014 A\n\n  &#34;AS IS&#34;\n</pre></details>\n<h3>📦 rustc-demangle-capi-0.1.0</h3>";
        let entries = dependency_entries(html, "rustc_demangle", "1.0.0");
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(
            (
                entry.name.as_str(),
                entry.version.as_str(),
                entry.license.as_str(),
                entry.authors.as_str()
            ),
            ("rustc-demangle", "0.1.28", "MIT OR Apache-2.0", "A <a@b.c>")
        );
        assert_eq!(
            entry.licenses[0].body,
            "Copyright (c) 2014 A\n\n  \"AS IS\""
        );
    }

    #[test]
    fn picks_the_linked_version_of_a_library() {
        let rlib = b"\0/cargo/registry/25cdd57fae9f0462/object-0.39.1library/std\0/cargo/registry/25cdd57fae9f0462/libc-0.2.191/src\0/cargo/registry/25cdd57fae9f0462/libc-0.2.19189a6src\0C:\\cargo\\registry\\25cdd57fae9f0462\\cfg-if-1.0.4\\src";
        let paths: BTreeSet<_> = source_paths(rlib).into_iter().collect();
        let picked = |library: &str, versions: &[&str]| {
            let entries = versions.iter().map(|version| Entry {
                name: library.into(),
                version: version.to_string(),
                licenses: vec![Text {
                    source: "LICENSE".into(),
                    body: version.to_string(),
                }],
                ..Entry::default()
            });
            linked_versions(library, entries.collect(), &paths)
                .into_iter()
                .map(|e| (e.version, e.licenses[0].source.clone()))
                .collect::<Vec<_>>()
        };
        let exact = |version: &str| vec![(version.to_string(), "LICENSE".to_string())];
        assert_eq!(
            picked("object", &["0.40.0", "0.39.1", "0.39.10"]),
            exact("0.39.1")
        );
        assert_eq!(picked("libc", &["0.2.19", "0.2.191"]), exact("0.2.191"));
        assert_eq!(picked("cfg_if", &["1.0.4", "1.0.5"]), exact("1.0.4"));
        assert_eq!(picked("adler2", &["2.0.1"]), exact("2.0.1"));

        // Only other versions have a notice.
        assert_eq!(
            picked("object", &["0.9.0", "0.40.0"]),
            [(
                "0.39.1".to_string(),
                "LICENSE; license text from object 0.40.0".to_string()
            )]
        );
        // No version has one, which `entries` reports as an error.
        assert!(picked("object", &[]).is_empty());
    }
}
