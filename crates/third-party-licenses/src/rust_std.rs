//! The Rust standard library, which every binary contains. Its notices come with the toolchain.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use regex::Regex;

use crate::Entry;
use crate::exceptions::{MUSL, MUSL_VERSION};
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

pub fn entries(sysroot: &Path, target: &str, rust: &str) -> Result<Vec<Entry>, String> {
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
    for file in fs::read_dir(&libraries_dir)
        .map_err(|e| format!("{}: {e}. Is the target installed?", libraries_dir.display()))?
    {
        let name = file.map_err(|e| e.to_string())?.file_name();
        if let Some((name, _)) = name
            .to_string_lossy()
            .strip_suffix(".rlib")
            .and_then(|name| name.strip_prefix("lib")?.rsplit_once('-'))
        {
            libraries.insert(name.to_string());
        }
    }
    if !libraries.contains("std") {
        return Err(format!("{} has no std", libraries_dir.display()));
    }
    for name in libraries {
        if IN_TREE.contains(&name.as_str()) {
            continue;
        }
        // Some libraries are only listed among the dependencies of the whole toolchain.
        let mut found = dependency_entries(&library, &name, rust);
        if found.is_empty() {
            found = dependency_entries(&toolchain, &name, rust);
        }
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
}
