//! Classify ignored Rust tests so intentional opt-outs are distinguishable
//! from tests blocked by missing setup or unresolved behavior.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use walkdir::WalkDir;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Good,
    Bad,
    Unclassified,
}

#[derive(Debug)]
struct IgnoredTest {
    path: PathBuf,
    line: usize,
    name: String,
    class: Class,
    reason: String,
}

/// Print workspace-wide good/bad ignored-test counts. Every ignored test must
/// say why it is ignored and whether the skip is intentional or needs follow-up.
pub fn run(root: &Path) -> Result<()> {
    let mut files = Vec::new();
    for directory in ["apps", "crates", "tests", "xtask"] {
        let base = root.join(directory);
        if !base.exists() {
            continue;
        }
        for entry in WalkDir::new(&base)
            .into_iter()
            .filter_entry(|entry| {
                !entry.file_type().is_dir()
                    || !matches!(
                        entry.file_name().to_str(),
                        Some("target" | ".git" | "node_modules")
                    )
            })
        {
            let entry = entry.with_context(|| format!("walking {}", base.display()))?;
            if entry.file_type().is_file()
                && entry.path().extension() == Some(OsStr::new("rs"))
            {
                files.push(entry.into_path());
            }
        }
    }
    files.sort();

    let mut ignored = Vec::new();
    for path in files {
        let source = fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let lines: Vec<_> = source.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            let Some((class, reason)) = classify_attribute(line) else {
                continue;
            };
            ignored.push(IgnoredTest {
                path: path.strip_prefix(root).unwrap_or(&path).to_owned(),
                line: index + 1,
                name: following_test_name(&lines, index),
                class,
                reason,
            });
        }
    }

    ignored.sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));
    let good = ignored.iter().filter(|test| test.class == Class::Good).count();
    let bad = ignored.iter().filter(|test| test.class == Class::Bad).count();
    let unclassified = ignored
        .iter()
        .filter(|test| test.class == Class::Unclassified)
        .count();

    println!(
        "IGNORED TESTS: {good} good ignored; {bad} bad ignored; {unclassified} unclassified; {} total",
        ignored.len()
    );
    println!("  good ignored = deliberately skipped tools, benchmarks, or documented opt-outs");
    println!("  bad ignored  = blocked tests or unresolved behavior requiring follow-up");
    println!("  unclassified = existing ignore attributes whose reason has not yet been reviewed");

    for test in ignored.iter().filter(|test| test.class == Class::Good) {
        println!(
            "  GOOD  {}:{} {} — {}",
            test.path.display(),
            test.line,
            test.name,
            test.reason
        );
    }
    for test in ignored.iter().filter(|test| test.class == Class::Bad) {
        println!(
            "  BAD  {}:{} {} — {}",
            test.path.display(),
            test.line,
            test.name,
            test.reason
        );
    }
    for test in ignored.iter().filter(|test| test.class == Class::Unclassified) {
        println!(
            "  UNCLASSIFIED  {}:{} {} — {}",
            test.path.display(),
            test.line,
            test.name,
            test.reason
        );
    }

    if unclassified != 0 {
        bail!(
            "{unclassified} ignored test(s) remain unclassified; review each existing ignore reason and assign good: or bad:"
        );
    }

    Ok(())
}

fn classify_attribute(line: &str) -> Option<(Class, String)> {
    let attribute = line.trim();
    if !attribute.starts_with("#[ignore") {
        return None;
    }

    let reason = attribute
        .strip_prefix("#[ignore = \"")
        .and_then(|value| value.strip_suffix("\"]"));

    let Some(reason) = reason else {
        return Some((Class::Unclassified, "missing string-literal reason".into()));
    };

    if let Some(detail) = reason.strip_prefix("good:") {
        let detail = detail.trim();
        return if detail.is_empty() {
            Some((Class::Unclassified, "empty good: reason".into()))
        } else {
            Some((Class::Good, detail.into()))
        };
    }
    if let Some(detail) = reason.strip_prefix("bad:") {
        let detail = detail.trim();
        return if detail.is_empty() {
            Some((Class::Unclassified, "empty bad: reason".into()))
        } else {
            Some((Class::Bad, detail.into()))
        };
    }

    Some((
        Class::Unclassified,
        format!("reason must start with good: or bad: ({reason})"),
    ))
}

fn following_test_name(lines: &[&str], attribute_line: usize) -> String {
    for line in lines.iter().skip(attribute_line + 1).take(24) {
        let line = line.trim();
        if line.starts_with("#[test]") || line.starts_with("#[ignore") {
            break;
        }
        if let Some(declaration) = line.strip_prefix("fn ") {
            return declaration
                .split(['(', '<', ' ', '\t'])
                .next()
                .unwrap_or("<unknown>")
                .to_owned();
        }
    }
    "<unknown>".into()
}

#[cfg(test)]
mod tests {
    use super::{Class, classify_attribute, following_test_name};

    #[test]
    fn ignore_categories_are_explicit_and_not_interchangeable() {
        assert_eq!(
            classify_attribute(r#"#[ignore = "good: benchmark"]"#),
            Some((Class::Good, "benchmark".into()))
        );
        assert_eq!(
            classify_attribute(r#"#[ignore = "bad: missing hardware fixture"]"#),
            Some((Class::Bad, "missing hardware fixture".into()))
        );
        assert_eq!(
            classify_attribute("#[ignore]"),
            Some((Class::Unclassified, "missing string-literal reason".into()))
        );
        assert_eq!(
            classify_attribute(r#"#[ignore = "maybe later"]"#),
            Some((
                Class::Unclassified,
                "reason must start with good: or bad: (maybe later)".into()
            ))
        );
        assert_eq!(classify_attribute("#[test]"), None);
    }

    #[test]
    fn finds_the_function_below_the_ignore_attribute() {
        let lines = ["#[test]", r#"#[ignore = "good: tool"]"#, "fn probe() {}"];
        assert_eq!(following_test_name(&lines, 1), "probe");
    }
}
