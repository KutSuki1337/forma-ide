use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::{
    excerpt, Result, RunResult, SourceLocation, TestCase, TestError, TestId, TestTarget, Verdict,
    MAX_NAME, MAX_TARGETS,
};

fn text(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes)
        .map_err(|_| TestError::tool("invalid UTF-8 in Cargo/libtest protocol"))
}

fn name(value: Option<&str>) -> Result<String> {
    let value = value.ok_or_else(|| TestError::tool("required harness identifier is absent"))?;
    if value.is_empty() || value.len() > MAX_NAME || value.chars().any(|c| c.is_control()) {
        return Err(TestError::tool(
            "unsupported or oversized harness identifier",
        ));
    }
    Ok(value.to_string())
}

pub(super) fn artifacts(stdout: &[u8]) -> Result<Vec<TestTarget>> {
    let mut groups = BTreeSet::new();
    let mut complete = false;
    for line in text(stdout)?.lines().filter(|l| !l.is_empty()) {
        let v: Value = serde_json::from_str(line)
            .map_err(|_| TestError::tool("non-JSON output during Cargo artifact discovery"))?;
        if v["reason"] == "build-finished" {
            complete = v["success"] == true;
            continue;
        }
        if v["reason"] != "compiler-artifact"
            || v["profile"]["test"] != true
            || v["executable"].is_null()
        {
            continue;
        }
        let kinds = v["target"]["kind"]
            .as_array()
            .ok_or_else(|| TestError::tool("artifact has no target kind"))?;
        let kind = if kinds.iter().any(|k| {
            matches!(
                k.as_str(),
                Some("lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro")
            )
        }) {
            "lib"
        } else if kinds.iter().any(|k| k == "test") {
            "test"
        } else if kinds.iter().any(|k| k == "bin") {
            "bin"
        } else {
            return Err(TestError::tool(
                "unsupported test target in Cargo artifact JSON",
            ));
        };
        groups.insert(TestTarget {
            package_id: name(v["package_id"].as_str())?,
            kind: kind.to_owned(),
            name: name(v["target"]["name"].as_str())?,
        });
        if groups.len() > MAX_TARGETS {
            return Err(TestError::tool("Cargo test-target count exceeds 128"));
        }
    }
    if !complete {
        return Err(TestError::tool(
            "Cargo did not report a successful complete build",
        ));
    }
    Ok(groups.into_iter().collect())
}

pub(super) fn names(stdout: &[u8]) -> Result<Vec<String>> {
    let mut result = Vec::new();
    for line in text(stdout)?.lines().filter(|s| !s.is_empty()) {
        if let Some(value) = line.strip_suffix(": test") {
            result.push(name(Some(value))?);
        } else if !line.ends_with(": benchmark") {
            // In terse mode an empty harness emits no lines. Do not silently
            // interpret arbitrary custom harness output as "no tests".
            return Err(TestError::tool(
                "test harness does not support stable libtest --list --format terse",
            ));
        }
    }
    Ok(result)
}

pub(super) fn build_failure(r: &RunResult) -> String {
    let mut out = String::new();
    for line in String::from_utf8_lossy(&r.stdout).lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value["reason"] == "compiler-message" && value["message"]["level"] == "error" {
            if let Some(rendered) = value["message"]["rendered"].as_str() {
                out.push_str(&excerpt(rendered.as_bytes()));
                out.push('\n');
                if out.len() >= 8192 {
                    break;
                }
            }
        }
    }
    out.push_str(&excerpt(&r.stderr));
    if out.trim().is_empty() {
        out = format!("Cargo build exited with {:?}", r.exit_code);
    }
    excerpt(out.as_bytes())
}

fn panic_location(line: &str) -> Option<SourceLocation> {
    let (_, site) = line.split_once(" panicked at ")?;
    let mut parts = site.trim_end_matches(':').rsplitn(3, ':');
    let column = parts.next()?.parse::<u32>().ok()?;
    let line = parts.next()?.parse::<u32>().ok()?;
    let path = parts.next()?.to_string();
    if path.is_empty() || line == 0 || column == 0 {
        return None;
    }
    Some(SourceLocation { path, line, column })
}

pub(super) fn verdicts(
    target: &TestTarget,
    selected: &[String],
    run: &RunResult,
) -> Result<Vec<TestCase>> {
    // Test panic messages may contain arbitrary non-UTF-8 data, unlike
    // Cargo artifact JSON. Keep the harness text usable without discarding it.
    let output = String::from_utf8_lossy(&run.stdout);
    let mismatch = || {
        TestError::tool(format!(
            "incomplete or unsupported libtest result for {} (exit {:?}): {}\n{}",
            target.name,
            run.exit_code,
            excerpt(&run.stdout),
            excerpt(&run.stderr)
        ))
    };
    let header = format!(
        "running {} test{}",
        selected.len(),
        if selected.len() == 1 { "" } else { "s" }
    );
    let mut lines = output.lines().skip_while(|line| *line != header);
    if lines.next().is_none() {
        return Err(mismatch());
    }
    let names: BTreeSet<&str> = selected.iter().map(String::as_str).collect();
    let mut marks: BTreeMap<&str, Verdict> = BTreeMap::new();
    for line in lines {
        if line == "failures:" || line.starts_with("test result: ") {
            break;
        }
        let Some((observed, verdict)) = line
            .strip_prefix("test ")
            .and_then(|s| s.rsplit_once(" ... "))
        else {
            continue;
        };
        let observed = names.get(observed).ok_or_else(mismatch)?;
        let verdict = match verdict {
            "ok" => Verdict::Passed,
            "FAILED" => Verdict::Failed,
            s if s == "ignored" || s.starts_with("ignored, ") => Verdict::Ignored,
            _ => return Err(mismatch()),
        };
        if marks.insert(observed, verdict).is_some() {
            return Err(mismatch());
        }
    }
    if marks.len() != selected.len() {
        return Err(mismatch());
    }
    let passed = marks.values().filter(|v| **v == Verdict::Passed).count();
    let failed = marks.values().filter(|v| **v == Verdict::Failed).count();
    let ignored = marks.len() - passed - failed;
    let summary = format!(
        "test result: {}. {} passed; {} failed; {} ignored;",
        if failed == 0 { "ok" } else { "FAILED" },
        passed,
        failed,
        ignored
    );
    if !output
        .lines()
        .rev()
        .find(|line| line.starts_with("test result: "))
        .is_some_and(|s| s.starts_with(&summary))
        || run.success() != (failed == 0)
    {
        return Err(mismatch());
    }

    let mut active: Option<&str> = None;
    let mut details: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
    let mut locations: BTreeMap<&str, SourceLocation> = BTreeMap::new();
    for line in output.lines().skip_while(|l| *l != "failures:").skip(1) {
        if line == "failures:" || line.starts_with("test result: ") {
            break;
        }
        if let Some(case) = line
            .strip_prefix("---- ")
            .and_then(|s| s.strip_suffix(" stdout ----"))
        {
            active = names
                .get(case)
                .copied()
                .filter(|n| marks[*n] == Verdict::Failed);
            continue;
        }
        if let Some(case) = active {
            if !locations.contains_key(case) {
                if let Some(loc) = panic_location(line) {
                    locations.insert(case, loc);
                }
            }
            let buf = details.entry(case).or_default();
            if buf.len() < 4096 {
                buf.push(b'\n');
                let n = (4096 - buf.len()).min(line.len());
                buf.extend_from_slice(&line.as_bytes()[..n]);
            }
        }
    }
    Ok(selected
        .iter()
        .map(|name| TestCase {
            id: TestId {
                target: target.clone(),
                name: name.clone(),
            },
            verdict: marks[name.as_str()],
            diagnostic: details
                .remove(name.as_str())
                .map(|b| excerpt(&b))
                .filter(|d| !d.is_empty()),
            location: locations.remove(name.as_str()),
        })
        .collect())
}
