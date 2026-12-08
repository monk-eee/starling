//! Companion ingestion for the official MCP conformance framework
//! (`modelcontextprotocol/conformance`, ADR-0010).
//!
//! Only the scenario name, each check `id` and its `status` are read. Every
//! other field (`details`, `metadata`, `errorMessage`, `logs`, `description`,
//! `specReferences`) can carry server payloads or private URLs and is dropped
//! during parsing (ADR-0004).

use std::{
    fmt,
    fs::{self, File},
    io::Read as _,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};

pub const SOURCE: &str = "modelcontextprotocol/conformance";
pub const FILE: &str = "upstream-conformance.json";
const CHECKS: &str = "checks.json";
const STANDALONE: &str = "checks";
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_DIR_ENTRIES: usize = 4096;
const MAX_SCENARIOS: usize = 512;
const MAX_CHECKS: usize = 100_000;
const MAX_IDENTIFIER: usize = 128;
const MAX_FAILED_IDS: usize = 64;
const MAX_LISTED_SCENARIOS: usize = 8;
const WIRE_SCHEMA_CHECK: &str = "wire-schema-valid";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Pass,
    Fail,
}

impl Verdict {
    fn of(failed: u64) -> Self {
        if failed == 0 { Self::Pass } else { Self::Fail }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Tally {
    pub passed: u64,
    pub failed: u64,
    pub warnings: u64,
    pub skipped: u64,
    pub info: u64,
}

impl Tally {
    fn add(&mut self, status: Status) {
        let slot = match status {
            Status::Success => &mut self.passed,
            Status::Failure => &mut self.failed,
            Status::Warning => &mut self.warnings,
            Status::Skipped => &mut self.skipped,
            Status::Info => &mut self.info,
        };
        *slot += 1;
    }

    fn merge(&mut self, other: &Self) {
        self.passed += other.passed;
        self.failed += other.failed;
        self.warnings += other.warnings;
        self.skipped += other.skipped;
        self.info += other.info;
    }

    fn total(&self) -> u64 {
        self.passed + self.failed + self.warnings + self.skipped + self.info
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Scenario {
    pub name: String,
    pub verdict: Verdict,
    #[serde(flatten)]
    pub tally: Tally,
    pub failed_check_ids: Vec<String>,
}

/// Aggregate shared by `summary.json` (`upstream_conformance`) and `upstream-conformance.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UpstreamConformance {
    pub source: &'static str,
    pub verdict: Verdict,
    pub scenarios_total: u64,
    pub scenarios_passed: u64,
    pub scenarios_failed: u64,
    pub checks_total: u64,
    #[serde(flatten)]
    pub tally: Tally,
    pub wire_schema_failures: u64,
    pub scenarios: Vec<Scenario>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Success,
    Failure,
    Warning,
    Skipped,
    Info,
}

impl Status {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "SUCCESS" => Self::Success,
            "FAILURE" => Self::Failure,
            "WARNING" => Self::Warning,
            "SKIPPED" => Self::Skipped,
            "INFO" => Self::Info,
            _ => return None,
        })
    }
}

/// The only fields read from an upstream `ConformanceCheck`; serde skips the rest unparsed.
#[derive(Deserialize)]
struct RawCheck {
    id: String,
    status: String,
}

/// Load a `checks.json` file, or a directory holding `checks.json` and/or
/// `<scenario dir>/checks.json` as written by `conformance server -o <dir>`.
pub fn load(path: &Path) -> Result<UpstreamConformance> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("reading upstream conformance results {}", path.display()))?;
    let files = if metadata.is_dir() {
        discover(path)?
    } else {
        vec![(STANDALONE.to_owned(), path.to_path_buf())]
    };
    let mut scenarios = Vec::with_capacity(files.len());
    let mut remaining = MAX_CHECKS;
    let mut wire_schema_failures = 0;
    for (name, file) in files {
        let checks = read_checks(&file, remaining)?;
        remaining -= checks.len();
        let mut tally = Tally::default();
        let mut failed_ids = Vec::new();
        for (index, check) in checks.into_iter().enumerate() {
            let status = Status::parse(&check.status).ok_or_else(|| {
                anyhow!(
                    "check {index} in {} has an unsupported status; expected SUCCESS, FAILURE, WARNING, SKIPPED or INFO",
                    file.display()
                )
            })?;
            tally.add(status);
            if status == Status::Failure {
                if check.id == WIRE_SCHEMA_CHECK {
                    wire_schema_failures += 1;
                }
                failed_ids.push(identifier(&check.id));
            }
        }
        failed_ids.sort();
        failed_ids.dedup();
        failed_ids.truncate(MAX_FAILED_IDS);
        scenarios.push(Scenario {
            name,
            verdict: Verdict::of(tally.failed),
            tally,
            failed_check_ids: failed_ids,
        });
    }
    let mut tally = Tally::default();
    for scenario in &scenarios {
        tally.merge(&scenario.tally);
    }
    let checks_total = tally.total();
    ensure!(
        checks_total != 0,
        "upstream conformance results {} contain no checks",
        path.display()
    );
    let scenarios_failed = scenarios
        .iter()
        .filter(|s| s.verdict == Verdict::Fail)
        .count() as u64;
    Ok(UpstreamConformance {
        source: SOURCE,
        verdict: Verdict::of(tally.failed),
        scenarios_total: scenarios.len() as u64,
        scenarios_passed: scenarios.len() as u64 - scenarios_failed,
        scenarios_failed,
        checks_total,
        tally,
        wire_schema_failures,
        scenarios,
    })
}

fn discover(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut files = Vec::new();
    let own = dir.join(CHECKS);
    if own.is_file() {
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .map_or_else(|| STANDALONE.to_owned(), scenario_name);
        files.push((name, own));
    }
    let entries = fs::read_dir(dir)
        .with_context(|| format!("listing upstream conformance results {}", dir.display()))?;
    let mut children = Vec::new();
    for (count, entry) in entries.enumerate() {
        ensure!(
            count < MAX_DIR_ENTRIES,
            "upstream conformance directory {} has more than {MAX_DIR_ENTRIES} entries",
            dir.display()
        );
        let entry = entry
            .with_context(|| format!("listing upstream conformance results {}", dir.display()))?;
        let checks = entry.path().join(CHECKS);
        if entry.path().is_dir() && checks.is_file() {
            let raw = entry.file_name().to_string_lossy().into_owned();
            children.push((scenario_name(&raw), raw, checks));
        }
    }
    // Sort by scenario, then the original directory name, so repeated runs stay deterministic.
    children.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    files.extend(children.into_iter().map(|(name, _, file)| (name, file)));
    ensure!(
        !files.is_empty(),
        "upstream conformance directory {} has no {CHECKS} or <scenario>/{CHECKS}",
        dir.display()
    );
    ensure!(
        files.len() <= MAX_SCENARIOS,
        "upstream conformance directory {} has more than {MAX_SCENARIOS} scenarios",
        dir.display()
    );
    Ok(files)
}

fn read_checks(file: &Path, remaining: usize) -> Result<Vec<RawCheck>> {
    let mut bytes = Vec::new();
    File::open(file)
        .and_then(|f| f.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes))
        .with_context(|| format!("reading upstream conformance checks {}", file.display()))?;
    ensure!(
        bytes.len() as u64 <= MAX_FILE_BYTES,
        "upstream conformance checks {} exceed 16 MiB",
        file.display()
    );
    // Report only the location: serde messages can quote untrusted values.
    let checks: Vec<RawCheck> = serde_json::from_slice(&bytes).map_err(|e| {
        anyhow!(
            "{} is not a {SOURCE} checks.json array of checks with string id and status (line {}, column {})",
            file.display(),
            e.line(),
            e.column()
        )
    })?;
    if checks.len() > remaining {
        bail!("upstream conformance results exceed {MAX_CHECKS} checks");
    }
    Ok(checks)
}

/// Recover the scenario from `server-<scenario>-<timestamp>`.
fn scenario_name(dir: &str) -> String {
    let name = dir.strip_prefix("server-").unwrap_or(dir);
    identifier(strip_timestamp(name))
}

fn strip_timestamp(name: &str) -> &str {
    // `createResultDir` replaces ':' and '.' in an ISO timestamp with '-'.
    for pattern in ["dddd-dd-ddTdd-dd-dd-dddZ", "dddd-dd-ddTdd-dd-ddZ"] {
        let Some(split) = name.len().checked_sub(pattern.len() + 1) else {
            continue;
        };
        let bytes = name.as_bytes();
        let tail = &bytes[split + 1..];
        let matches = tail.iter().zip(pattern.bytes()).all(|(&c, p)| match p {
            b'd' => c.is_ascii_digit(),
            literal => c == literal,
        });
        if split > 0 && bytes[split] == b'-' && matches {
            return &name[..split];
        }
    }
    match name.rsplit_once('-') {
        Some((head, digits))
            if !head.is_empty()
                && digits.len() >= 8
                && digits.bytes().all(|c| c.is_ascii_digit()) =>
        {
            head
        }
        _ => name,
    }
}

fn identifier(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'))
        .take(MAX_IDENTIFIER)
        .collect();
    if clean.is_empty() {
        "unnamed".into()
    } else {
        clean
    }
}

fn plural(count: u64, word: &str) -> String {
    format!("{count} {word}{}", if count == 1 { "" } else { "s" })
}

impl UpstreamConformance {
    /// The run failure reason when the upstream results include a failed check.
    pub fn failure(&self) -> Option<String> {
        if self.verdict == Verdict::Pass {
            return None;
        }
        let failed: Vec<_> = self
            .scenarios
            .iter()
            .filter(|s| s.verdict == Verdict::Fail)
            .collect();
        let mut listed: Vec<String> = failed
            .iter()
            .take(MAX_LISTED_SCENARIOS)
            .map(|s| format!("{} [{}]", s.name, s.failed_check_ids.join(", ")))
            .collect();
        if failed.len() > MAX_LISTED_SCENARIOS {
            listed.push(format!("and {} more", failed.len() - MAX_LISTED_SCENARIOS));
        }
        Some(format!(
            "upstream conformance failed: {}/{} scenarios failed, {} failed: {}",
            self.scenarios_failed,
            self.scenarios_total,
            plural(self.tally.failed, "check"),
            listed.join("; ")
        ))
    }
}

impl fmt::Display for UpstreamConformance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Upstream conformance ({SOURCE}): {} \u{2014} {}/{} scenarios, {} ({} passed, {} failed, {}, {})",
            self.verdict.label().to_uppercase(),
            self.scenarios_passed,
            self.scenarios_total,
            plural(self.checks_total, "check"),
            self.tally.passed,
            self.tally.failed,
            plural(self.tally.warnings, "warning"),
            plural(self.wire_schema_failures, "wire-schema failure"),
        )?;
        for scenario in self.scenarios.iter().filter(|s| s.verdict == Verdict::Fail) {
            writeln!(
                f,
                "  {} failed: {}",
                scenario.name,
                scenario.failed_check_ids.join(", ")
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
