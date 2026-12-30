//! Writes the THIRD_PARTY_LICENSES file for the adc binary of one target. See README.md.

mod exceptions;
mod rust_std;
mod texts;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::{env, fs};

use exceptions::{
    APACHE_2_0, EMBEDDED, Embedded, MISSING_NOTICES, MISSING_TEXTS, MissingNotice, MissingText,
};
use serde_json::Value;
use texts::{Text, copyright_line};

const PACKAGE: &str = "adc-cli";

#[derive(Clone, Default)]
pub struct Entry {
    name: String,
    version: String,
    license: String,
    inside: Option<String>,
    authors: String,
    licenses: Vec<Text>,
    notices: Vec<Text>,
    comments: Vec<Text>,
}

struct Package {
    name: String,
    version: String,
    license: String,
    authors: String,
    dir: PathBuf,
}

impl Package {
    fn id(&self) -> String {
        format!("{} {}", self.name, self.version)
    }
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "{program} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout).map_err(|e| format!("{program}: {e}"))
}

/// All registry packages in the lock file.
fn packages(cargo: &str) -> Result<Vec<Package>, String> {
    let metadata: Value = serde_json::from_str(&run(
        cargo,
        &["metadata", "--format-version", "1", "--locked"],
    )?)
    .map_err(|e| format!("cargo metadata: {e}"))?;
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    Ok(metadata["packages"]
        .as_array()
        .ok_or("cargo metadata has no packages")?
        .iter()
        .filter(|package| !package["source"].is_null())
        .map(|package| Package {
            name: text(&package["name"]),
            version: text(&package["version"]),
            license: text(&package["license"]),
            authors: package["authors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
            dir: Path::new(&text(&package["manifest_path"]))
                .parent()
                .unwrap_or(Path::new(""))
                .to_path_buf(),
        })
        .collect())
}

/// `name version` of every dependency of adc for `target`, including procedural macros,
/// whose output ends up in the binary.
fn dependencies(cargo: &str, target: &str) -> Result<BTreeSet<String>, String> {
    let tree = run(
        cargo,
        &[
            "tree",
            "--locked",
            "--package",
            PACKAGE,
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
    let dependencies: BTreeSet<String> = tree
        .lines()
        .filter(|line| {
            !line
                .replace("(proc-macro)", "")
                .trim_end_matches(" (*)")
                .contains('(')
        })
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            Some(format!(
                "{} {}",
                words.next()?,
                words.next()?.strip_prefix('v')?
            ))
        })
        .collect();
    if dependencies.is_empty() {
        return Err(format!("{PACKAGE} has no dependencies on {target}"));
    }
    Ok(dependencies)
}

fn package_entry(
    package: &Package,
    missing_texts: &[MissingText],
    missing_notices: &[MissingNotice],
    errors: &mut Vec<String>,
) -> Result<Entry, String> {
    let id = package.id();
    let mut texts = texts::collect(&package.dir)?;
    let exception = missing_texts
        .iter()
        .find(|e| e.krate == package.name && e.version == package.version);
    if package.license.is_empty() {
        errors.push(format!("{id} declares no license"));
    }
    match exception {
        Some(_) if texts.covers_crate => errors.push(format!(
            "{id} has a license text, remove it from MISSING_TEXTS"
        )),
        Some(exception) if exception.license != package.license => errors.push(format!(
            "{id} declares {}, but MISSING_TEXTS records {}",
            package.license, exception.license
        )),
        Some(exception) => texts.licenses.insert(
            0,
            Text {
                source: exception.source.into(),
                body: exception.text.trim_end().into(),
            },
        ),
        None if !texts.covers_crate => errors.push(format!(
            "{id} ({}) has no license text, add the one from upstream to MISSING_TEXTS",
            package.license
        )),
        None => {}
    }
    if let Some(notice) = missing_notices
        .iter()
        .find(|e| e.krate == package.name && e.version == package.version)
    {
        if texts.notices.iter().any(|text| text.source == "NOTICE") {
            errors.push(format!("{id} has a NOTICE, remove it from MISSING_NOTICES"));
        }
        texts.notices.insert(
            0,
            Text {
                source: notice.source.into(),
                body: notice.text.into(),
            },
        );
    }
    Ok(Entry {
        name: package.name.clone(),
        version: package.version.clone(),
        license: package.license.clone(),
        inside: None,
        authors: package.authors.clone(),
        licenses: texts.licenses,
        notices: texts.notices,
        comments: texts.comments,
    })
}

fn embedded_entries(
    embedded: &[Embedded],
    shipped: &[&Package],
    errors: &mut Vec<String>,
) -> Vec<Entry> {
    let mut entries = Vec::new();
    for item in embedded {
        let (file, needle) = item.evidence;
        let hosts: Vec<_> = shipped.iter().filter(|p| p.name == item.inside).collect();
        let with_evidence: Vec<_> = hosts
            .iter()
            .filter(|p| fs::read_to_string(p.dir.join(file)).is_ok_and(|s| s.contains(needle)))
            .collect();
        if !hosts.is_empty() && with_evidence.is_empty() {
            errors.push(format!(
                "{} has no \"{needle}\" in {file}, check the EMBEDDED entry for {}",
                item.inside, item.name
            ));
        }
        entries.extend(with_evidence.iter().map(|package| Entry {
            name: item.name.into(),
            version: format!("as included in {}", package.id()),
            license: item.license.into(),
            inside: Some(package.id()),
            authors: item.copyright.unwrap_or_default().into(),
            licenses: vec![Text {
                source: item.source.into(),
                body: item.text.trim_end().into(),
            }],
            ..Entry::default()
        }));
    }
    entries
}

/// Exceptions that match no dependency on any platform.
fn unused_exceptions(
    everywhere: &BTreeSet<String>,
    missing_texts: &[MissingText],
    missing_notices: &[MissingNotice],
    embedded: &[Embedded],
) -> Vec<String> {
    let missing = missing_texts
        .iter()
        .map(|e| ("MISSING_TEXTS", e.krate, e.version))
        .chain(
            missing_notices
                .iter()
                .map(|e| ("MISSING_NOTICES", e.krate, e.version)),
        )
        .filter(|(_, krate, version)| !everywhere.contains(&format!("{krate} {version}")))
        .map(|(table, krate, version)| {
            format!("{krate} {version} is in {table}, but adc does not depend on it")
        });
    let embedded = embedded
        .iter()
        .filter(|e| {
            !everywhere
                .iter()
                .any(|id| id.split(' ').next() == Some(e.inside))
        })
        .map(|e| {
            format!(
                "{} is in EMBEDDED, but adc does not depend on {}",
                e.name, e.inside
            )
        });
    missing.chain(embedded).collect()
}

/// Some projects only publish the short header that refers to the Apache License.
fn complete_apache_license(entry: &mut Entry) {
    let has = |text: &str| {
        entry
            .licenses
            .iter()
            .any(|l| l.body.to_lowercase().contains(text))
    };
    if entry.license.contains("Apache-2.0")
        && has("apache")
        && !has("terms and conditions for use")
        && !has("permission is hereby granted")
    {
        entry.licenses.push(Text {
            source: "standard text, https://www.apache.org/licenses/LICENSE-2.0.txt".into(),
            body: APACHE_2_0.trim_end().into(),
        });
    }
}

fn render(target: &str, entries: &[Entry]) -> String {
    let mut out = format!(
        "Third-party software in adc ({target})\n\n\
         This product includes the {} third-party components listed below.\n\
         Each one is distributed under its own license, reproduced here in full.\n",
        entries.len()
    );
    for entry in entries {
        out += &format!(
            "\n{}\nName: {}\nVersion: {}\nLicense: {}\n",
            "=".repeat(80),
            entry.name,
            entry.version,
            entry.license
        );
        if let Some(inside) = &entry.inside {
            out += &format!("Included in: {inside}\n");
        }
        let texts = || {
            entry
                .licenses
                .iter()
                .chain(&entry.notices)
                .chain(&entry.comments)
        };
        let mut copyrights: Vec<&str> = Vec::new();
        for line in texts()
            .flat_map(|text| text.body.lines())
            .filter_map(copyright_line)
        {
            let line = line.strip_prefix("Copyright: ").unwrap_or(line);
            if !copyrights.contains(&line) {
                copyrights.push(line);
            }
        }
        for line in &copyrights {
            out += &format!("Copyright: {line}\n");
        }
        if copyrights.is_empty() {
            out += &match entry.authors.as_str() {
                "" => "Copyright: the license text has no copyright line\n".to_string(),
                authors => {
                    format!("Copyright: {authors} (the license text has no copyright line)\n")
                }
            };
        }
        for (kind, list) in [
            ("License text", &entry.licenses),
            ("Notice", &entry.notices),
            ("Notice in a source file", &entry.comments),
        ] {
            for text in list {
                out += &format!("\n--- {kind} ({}) ---\n\n{}\n", text.source, text.body);
            }
        }
    }
    // Git checks the texts of this crate out with CRLF on Windows.
    out.replace("\r\n", "\n")
}

fn generate(target: Option<String>) -> Result<String, String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let rustc_info = run(&rustc, &["-vV"])?;
    let info = |key: &str| {
        rustc_info
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .ok_or_else(|| format!("rustc -vV prints no {key}"))
    };
    let target = match target {
        Some(target) => target,
        None => info("host: ")?.to_string(),
    };
    let sysroot = run(&rustc, &["--print", "sysroot"])?;

    let packages = packages(&cargo)?;
    let shipped = dependencies(&cargo, &target)?;
    let mut errors = unused_exceptions(
        &dependencies(&cargo, "all")?,
        MISSING_TEXTS,
        MISSING_NOTICES,
        EMBEDDED,
    );
    let mut entries = rust_std::entries(
        Path::new(sysroot.trim()),
        &target,
        info("release: ")?,
        info("LLVM version: ")?,
    )?;
    let shipped = shipped
        .iter()
        .map(|id| {
            packages
                .iter()
                .find(|package| package.id() == *id)
                .ok_or_else(|| format!("cargo metadata has no {id}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    for package in &shipped {
        entries.push(package_entry(
            package,
            MISSING_TEXTS,
            MISSING_NOTICES,
            &mut errors,
        )?);
    }
    entries.extend(embedded_entries(EMBEDDED, &shipped, &mut errors));
    for entry in &mut entries {
        complete_apache_license(entry);
        if entry.licenses.is_empty() && !errors.iter().any(|e| e.starts_with(&entry.name)) {
            errors.push(format!(
                "{} {} has no license text",
                entry.name, entry.version
            ));
        }
    }
    if !errors.is_empty() {
        return Err(format!(
            "update crates/third-party-licenses/src/exceptions.rs:\n  {}",
            errors.join("\n  ")
        ));
    }
    entries.sort_by_key(|entry| (entry.name.to_lowercase(), entry.version.clone()));
    eprintln!("{} third-party components for {target}", entries.len());
    Ok(render(&target, &entries))
}

fn main() -> ExitCode {
    let mut target = None;
    let mut output = None;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match (arg.as_str(), args.next()) {
            ("--target", Some(value)) => target = Some(value),
            ("--output", Some(value)) => output = Some(value),
            _ => {
                eprintln!("usage: third-party-licenses [--target <triple>] --output <file>");
                return ExitCode::FAILURE;
            }
        }
    }
    let Some(output) = output else {
        eprintln!("--output is required");
        return ExitCode::FAILURE;
    };
    let result = generate(target)
        .and_then(|text| fs::write(&output, text).map_err(|e| format!("{output}: {e}")));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Cannot generate the third-party license file: {error}");
            ExitCode::FAILURE
        }
    }
}
