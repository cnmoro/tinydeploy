//! Reads JUnit-style XML test reports.

use crate::model::{TestFailure, TestSummary};
use crate::util;
use std::path::{Path, PathBuf};

const MAX_FAILURES: usize = 50;
const MAX_REPORT_BYTES: u64 = 20 * 1024 * 1024;

pub fn add_report(summary: &mut TestSummary, xml: &str) -> Result<(), String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| e.to_string())?;
    for case in doc.descendants().filter(|n| n.has_tag_name("testcase")) {
        summary.total += 1;
        if case.children().any(|c| c.has_tag_name("skipped")) {
            summary.skipped += 1;
        }
        let Some(problem) = case
            .children()
            .find(|c| c.has_tag_name("failure") || c.has_tag_name("error"))
        else {
            continue;
        };
        summary.failed += 1;
        if summary.failures.len() < MAX_FAILURES {
            let name = [case.attribute("classname"), case.attribute("name")]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" › ");
            let message = problem
                .attribute("message")
                .or(problem.text())
                .unwrap_or("")
                .trim();
            summary.failures.push(TestFailure {
                name,
                message: util::truncate(message, 1000).to_string(),
            });
        }
    }
    Ok(())
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            let name = entry.file_name();
            if depth < 12 && name != ".git" && name != "node_modules" {
                walk(&path, depth + 1, out);
            }
        } else if kind.is_file() {
            out.push(path);
        }
    }
}

/// Reads every report below `root` that matches one of the patterns.
pub fn collect(
    root: &Path,
    patterns: &[String],
    log: &mut dyn FnMut(String),
) -> Option<TestSummary> {
    if patterns.is_empty() {
        return None;
    }
    let mut files = Vec::new();
    walk(root, 0, &mut files);
    files.sort();
    let mut summary = TestSummary::default();
    let mut found = false;
    for file in files {
        let relative = file.strip_prefix(root).unwrap_or(&file).to_string_lossy();
        if !patterns.iter().any(|p| util::glob_match(p, &relative)) {
            continue;
        }
        if file.metadata().is_ok_and(|m| m.len() > MAX_REPORT_BYTES) {
            log(format!("report {relative} is larger than 20 MB; ignored"));
            continue;
        }
        let parsed = std::fs::read_to_string(&file).map_err(|e| e.to_string());
        match parsed.and_then(|xml| add_report(&mut summary, &xml)) {
            Ok(()) => found = true,
            Err(e) => log(format!("cannot read report {relative}: {e}")),
        }
    }
    if !found {
        log("no test report matched 'reports'".into());
    }
    found.then_some(summary)
}

#[cfg(test)]
mod tests {
    #[test]
    fn counts_failures() {
        let mut s = Default::default();
        super::add_report(
            &mut s,
            r#"<testsuites><testsuite><testcase classname="a" name="ok"/>
               <testcase classname="a" name="bad"><failure message="boom">trace</failure></testcase>
               <testcase name="later"><skipped/></testcase></testsuite></testsuites>"#,
        )
        .unwrap();
        assert_eq!((s.total, s.failed, s.skipped), (3, 1, 1));
        assert_eq!(s.failures[0].name, "a › bad");
        assert_eq!(s.failures[0].message, "boom");
    }
}
