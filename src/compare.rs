//! Baseline comparison and regression detection (ADR-0010).
//!
//! Comparisons read only aggregate fields from `summary.json`; workload payloads,
//! case titles and credentials are never read back or echoed (ADR-0004).

use std::{
    collections::BTreeMap,
    fmt,
    fs::File,
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::{
    acceptance::{GateStatus, specified},
    config::Config,
    metrics::{Outcome, Summary},
};

const SUMMARY: &str = "summary.json";
pub const COMPARISON: &str = "comparison.json";
const MAX_SUMMARY_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Default, Deserialize)]
pub struct Stats {
    pub count: u64,
    pub failed: u64,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub p99_ms: Option<f64>,
    #[serde(default)]
    pub outcomes: BTreeMap<String, u64>,
}

impl From<&Summary> for Stats {
    fn from(s: &Summary) -> Self {
        Self {
            count: s.count,
            failed: s.failed,
            p50_ms: s.p50_ms,
            p95_ms: s.p95_ms,
            p99_ms: s.p99_ms,
            outcomes: s
                .outcomes
                .iter()
                .map(|(k, v)| (k.label().to_owned(), *v))
                .collect(),
        }
    }
}

impl Stats {
    fn outcome(&self, outcome: Outcome) -> u64 {
        self.outcomes.get(outcome.label()).copied().unwrap_or(0)
    }

    fn error_rate_pct(&self) -> Option<f64> {
        ratio(self.failed, self.count)
    }
}

fn ratio(numerator: u64, denominator: u64) -> Option<f64> {
    (denominator != 0).then(|| 100.0 * numerator as f64 / denominator as f64)
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RunLabel {
    pub name: String,
    pub target_origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

impl From<&Config> for RunLabel {
    fn from(cfg: &Config) -> Self {
        Self {
            name: cfg.run.name.clone(),
            target_origin: cfg.target.endpoint().origin().ascii_serialization(),
            protocol: Some(cfg.target.protocol.as_str().to_owned()),
            endpoint: Some(
                cfg.target
                    .selected
                    .as_deref()
                    .unwrap_or("default")
                    .to_owned(),
            ),
        }
    }
}

/// Aggregate measurements shared by a saved summary and a just-finished run.
#[derive(Clone, Default, Deserialize)]
pub struct Measurements {
    pub elapsed_ms: u64,
    pub calls: Stats,
    #[serde(default)]
    pub operations: BTreeMap<String, Stats>,
}

impl Measurements {
    pub fn observed(
        elapsed_ms: u64,
        calls: &Summary,
        operations: &BTreeMap<String, Summary>,
    ) -> Self {
        Self {
            elapsed_ms,
            calls: calls.into(),
            operations: operations
                .iter()
                .map(|(k, v)| (k.clone(), v.into()))
                .collect(),
        }
    }

    fn throughput_rps(&self) -> Option<f64> {
        (self.elapsed_ms != 0).then(|| self.calls.count as f64 / (self.elapsed_ms as f64 / 1000.0))
    }

    fn protocol_violations(&self) -> u64 {
        self.operations
            .values()
            .map(|s| s.outcome(Outcome::Protocol) + s.outcome(Outcome::ProtocolVersion))
            .sum()
    }

    fn share(&self, select: impl Fn(&str) -> bool, outcome: Outcome) -> Option<f64> {
        let (hits, total) = self
            .operations
            .iter()
            .filter(|(k, _)| select(k))
            .fold((0, 0), |(h, t), (_, s)| {
                (h + s.outcome(outcome), t + s.count)
            });
        ratio(hits, total)
    }

    fn tool_error_rate_pct(&self) -> Option<f64> {
        self.share(|k| k.starts_with("tools/call/"), Outcome::ToolError)
    }

    fn initialize_success_rate_pct(&self) -> Option<f64> {
        self.share(
            |k| matches!(k, "initialize" | "server/discover"),
            Outcome::Success,
        )
    }
}

/// The aggregate subset of a Starling `summary.json` used as a comparison baseline.
#[derive(Clone, Deserialize)]
pub struct BaselineSummary {
    pub schema_version: u32,
    pub status: String,
    pub run: RunLabel,
    #[serde(flatten)]
    pub measurements: Measurements,
}

fn summary_path(path: &Path) -> PathBuf {
    if path.is_dir() {
        path.join(SUMMARY)
    } else {
        path.to_path_buf()
    }
}

fn read_summary(path: &Path, role: &str) -> Result<BaselineSummary> {
    let file = summary_path(path);
    let mut bytes = Vec::new();
    File::open(&file)
        .and_then(|f| f.take(MAX_SUMMARY_BYTES + 1).read_to_end(&mut bytes))
        .with_context(|| format!("reading {role} summary {}", file.display()))?;
    ensure!(
        bytes.len() as u64 <= MAX_SUMMARY_BYTES,
        "{role} summary {} exceeds 32 MiB",
        file.display()
    );
    // Report only the location: serde messages can quote document values.
    let summary: BaselineSummary = serde_json::from_slice(&bytes).map_err(|e| {
        anyhow!(
            "{role} {} is not a Starling summary.json (line {}, column {})",
            file.display(),
            e.line(),
            e.column()
        )
    })?;
    ensure!(
        summary.schema_version == 1,
        "{role} summary {} uses an unsupported schema_version",
        file.display()
    );
    Ok(summary)
}

/// Load and validate a baseline: a completed run with workload samples.
pub fn load_baseline(path: &Path) -> Result<BaselineSummary> {
    let summary = read_summary(path, "baseline")?;
    if summary.status != "completed" {
        bail!(
            "baseline {} is not a completed run; save a baseline from a run that finished cleanly",
            summary_path(path).display()
        );
    }
    ensure!(
        summary.measurements.calls.count != 0 && summary.measurements.elapsed_ms != 0,
        "baseline {} has no completed workload requests",
        summary_path(path).display()
    );
    Ok(summary)
}

#[derive(Clone, Copy)]
pub struct Limit {
    inclusive: bool,
    value: f64,
}

impl Limit {
    fn allows(self, observed: f64) -> bool {
        if self.inclusive {
            observed <= self.value
        } else {
            observed < self.value
        }
    }
}

impl<'de> Deserialize<'de> for Limit {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        let rest = text
            .trim()
            .strip_prefix('<')
            .ok_or_else(|| de::Error::custom("expected < or <="))?;
        let (inclusive, rest) = rest.strip_prefix('=').map_or((false, rest), |s| (true, s));
        let number = rest
            .trim()
            .strip_suffix('%')
            .ok_or_else(|| de::Error::custom("an explicit % unit is required"))?
            .trim_end();
        let value: f64 = number
            .parse()
            .map_err(|_| de::Error::custom("expected a non-negative finite percentage"))?;
        if !value.is_finite() || value < 0.0 {
            return Err(de::Error::custom(
                "expected a non-negative finite percentage",
            ));
        }
        Ok(Self { inclusive, value })
    }
}

impl fmt::Display for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let op = if self.inclusive { "<=" } else { "<" };
        write!(f, "{op} {}%", self.value)
    }
}

impl Serialize for Limit {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

#[derive(Clone, Copy)]
pub struct CountLimit {
    op: &'static str,
    value: u64,
}

impl CountLimit {
    fn allows(self, observed: u64) -> bool {
        match self.op {
            "<" => observed < self.value,
            "==" => observed == self.value,
            _ => observed <= self.value,
        }
    }
}

impl<'de> Deserialize<'de> for CountLimit {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Count {
            Integer(u64),
            Expression(String),
        }
        match Count::deserialize(d)? {
            Count::Integer(value) => Ok(Self { op: "<=", value }),
            Count::Expression(text) => {
                let text = text.trim();
                let (op, rest) = ["==", "<=", "<"]
                    .into_iter()
                    .find_map(|op| text.strip_prefix(op).map(|rest| (op, rest)))
                    .ok_or_else(|| de::Error::custom("expected ==, <= or <"))?;
                let value = rest
                    .trim()
                    .parse()
                    .map_err(|_| de::Error::custom("expected a non-negative integer count"))?;
                Ok(Self { op, value })
            }
        }
    }
}

impl fmt::Display for CountLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.op, self.value)
    }
}

impl Serialize for CountLimit {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

/// Regression rules under `baseline:`; they apply only when a baseline is supplied.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Criteria {
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    p50_regression: Option<Limit>,
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    p95_regression: Option<Limit>,
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    p99_regression: Option<Limit>,
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    throughput_drop: Option<Limit>,
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    error_rate_increase: Option<Limit>,
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    protocol_violations_increase: Option<CountLimit>,
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    tool_error_rate_increase: Option<Limit>,
}

impl Criteria {
    pub fn from_map<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Self>, D::Error> {
        struct Rules;
        impl<'de> de::Visitor<'de> for Rules {
            type Value = Criteria;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a mapping of baseline regression rules")
            }
            fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<Criteria, A::Error> {
                Criteria::deserialize(de::value::MapAccessDeserializer::new(map))
            }
        }
        d.deserialize_map(Rules).map(Some)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.p50_regression.is_some()
                || self.p95_regression.is_some()
                || self.p99_regression.is_some()
                || self.throughput_drop.is_some()
                || self.error_rate_increase.is_some()
                || self.protocol_violations_increase.is_some()
                || self.tool_error_rate_increase.is_some(),
            "baseline requires at least one of p50_regression, p95_regression, p99_regression, throughput_drop, error_rate_increase, protocol_violations_increase or tool_error_rate_increase"
        );
        Ok(())
    }

    fn evaluate(&self, c: &Comparison, complete: bool) -> Regression {
        let mut checks = Vec::new();
        let mut record = |rule: Rule, expected: String, observed: Option<f64>, met: bool| {
            checks.push(RegressionCheck {
                metric: rule.metric,
                expected,
                baseline: rule.delta.baseline,
                current: rule.delta.current,
                unit: rule.unit,
                measure: rule.measure,
                observed,
                observed_unit: rule.observed_unit,
                passed: (complete && observed.is_some()).then_some(met),
                precision: rule.precision,
            });
        };
        for (metric, limit, delta) in [
            ("p50_regression", self.p50_regression, &c.p50_ms),
            ("p95_regression", self.p95_regression, &c.p95_ms),
            ("p99_regression", self.p99_regression, &c.p99_ms),
        ] {
            if let Some(limit) = limit {
                let observed = delta.change_pct;
                record(
                    Rule::new(metric, delta, "ms", "regression", "%", 1),
                    limit.to_string(),
                    observed,
                    observed.is_some_and(|v| limit.allows(v)),
                );
            }
        }
        if let Some(limit) = self.throughput_drop {
            let observed = c.throughput_rps.change_pct.map(|v| -v);
            record(
                Rule::new(
                    "throughput_drop",
                    &c.throughput_rps,
                    "req/s",
                    "drop",
                    "%",
                    1,
                ),
                limit.to_string(),
                observed,
                observed.is_some_and(|v| limit.allows(v)),
            );
        }
        for (metric, limit, delta) in [
            (
                "error_rate_increase",
                self.error_rate_increase,
                &c.error_rate_pct,
            ),
            (
                "tool_error_rate_increase",
                self.tool_error_rate_increase,
                &c.tool_error_rate_pct,
            ),
        ] {
            if let Some(limit) = limit {
                let observed = delta.delta;
                record(
                    Rule::new(metric, delta, "%", "increase", " pp", 2),
                    limit.to_string(),
                    observed,
                    observed.is_some_and(|v| limit.allows(v)),
                );
            }
        }
        if let Some(limit) = self.protocol_violations_increase {
            let v = &c.protocol_violations;
            let increase = v.current.saturating_sub(v.baseline);
            let delta = Delta {
                baseline: Some(v.baseline as f64),
                current: Some(v.current as f64),
                delta: None,
                change_pct: None,
            };
            record(
                Rule::new(
                    "protocol_violations_increase",
                    &delta,
                    "violations",
                    "increase",
                    "",
                    0,
                ),
                limit.to_string(),
                Some(increase as f64),
                limit.allows(increase),
            );
        }
        let status = if checks.iter().any(|c| c.passed.is_none()) {
            GateStatus::Incomplete
        } else if checks.iter().any(|c| c.passed == Some(false)) {
            GateStatus::Failed
        } else {
            GateStatus::Passed
        };
        Regression { status, checks }
    }
}

struct Rule<'a> {
    metric: &'static str,
    delta: &'a Delta,
    unit: &'static str,
    measure: &'static str,
    observed_unit: &'static str,
    precision: usize,
}

impl<'a> Rule<'a> {
    fn new(
        metric: &'static str,
        delta: &'a Delta,
        unit: &'static str,
        measure: &'static str,
        observed_unit: &'static str,
        precision: usize,
    ) -> Self {
        Self {
            metric,
            delta,
            unit,
            measure,
            observed_unit,
            precision,
        }
    }
}

#[derive(Clone, Serialize)]
pub struct RegressionCheck {
    pub metric: &'static str,
    pub expected: String,
    pub baseline: Option<f64>,
    pub current: Option<f64>,
    pub unit: &'static str,
    pub measure: &'static str,
    pub observed: Option<f64>,
    pub observed_unit: &'static str,
    pub passed: Option<bool>,
    #[serde(skip)]
    precision: usize,
}

fn value(v: Option<f64>, precision: usize, unit: &str) -> String {
    match v {
        Some(v) if unit == "%" => format!("{v:.precision$}%"),
        Some(v) => format!("{v:.precision$} {unit}"),
        None => "n/a".into(),
    }
}

fn signed(v: Option<f64>, precision: usize, unit: &str) -> String {
    v.map_or_else(|| "n/a".into(), |v| format!("{v:+.precision$}{unit}"))
}

impl fmt::Display for RegressionCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = self.metric.rsplit_once('_').map_or(self.metric, |(n, _)| n);
        let (p, unit) = match self.unit {
            "ms" | "req/s" => (1, self.unit),
            "violations" => (0, ""),
            _ => (2, "%"),
        };
        let shown = |v| value(v, p, unit).trim_end().to_owned();
        write!(
            f,
            "{name} = {} | baseline = {} | {} = {} | expected {} [{}]",
            shown(self.current),
            shown(self.baseline),
            self.measure,
            signed(self.observed, self.precision, self.observed_unit),
            self.expected,
            match self.passed {
                Some(true) => "PASSED",
                Some(false) => "FAILED",
                None => "INCOMPLETE",
            }
        )
    }
}

#[derive(Clone, Serialize)]
pub struct Regression {
    pub status: GateStatus,
    pub checks: Vec<RegressionCheck>,
}

impl Regression {
    pub fn failure(&self) -> Option<String> {
        let list = |pick: fn(&RegressionCheck) -> bool| {
            self.checks
                .iter()
                .filter(|c| pick(c))
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        };
        match self.status {
            GateStatus::Passed => None,
            GateStatus::Failed => Some(format!(
                "baseline regression gate failed: {}",
                list(|c| c.passed == Some(false))
            )),
            GateStatus::Incomplete => Some(format!(
                "baseline regression gate incomplete: {}",
                list(|c| c.passed.is_none())
            )),
        }
    }
}

#[derive(Clone, Serialize)]
pub struct Delta {
    pub baseline: Option<f64>,
    pub current: Option<f64>,
    pub delta: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_pct: Option<f64>,
}

impl Delta {
    fn absolute(baseline: Option<f64>, current: Option<f64>) -> Self {
        Self {
            baseline,
            current,
            delta: baseline.zip(current).map(|(b, c)| c - b),
            change_pct: None,
        }
    }

    fn relative(baseline: Option<f64>, current: Option<f64>) -> Self {
        let mut delta = Self::absolute(baseline, current);
        delta.change_pct = baseline
            .zip(current)
            .filter(|(b, _)| *b > 0.0)
            .map(|(b, c)| 100.0 * (c - b) / b);
        delta
    }
}

#[derive(Clone, Serialize)]
pub struct CountDelta {
    pub baseline: u64,
    pub current: u64,
    pub delta: i64,
}

impl CountDelta {
    fn new(baseline: u64, current: u64) -> Self {
        let delta = if current >= baseline {
            i64::try_from(current - baseline).unwrap_or(i64::MAX)
        } else {
            i64::try_from(baseline - current).map_or(i64::MIN, |v| -v)
        };
        Self {
            baseline,
            current,
            delta,
        }
    }
}

#[derive(Clone, Serialize)]
pub struct OperationDelta {
    pub count: CountDelta,
    pub p95_ms: Delta,
    pub error_rate_pct: Delta,
}

#[derive(Clone, Serialize)]
pub struct Side {
    #[serde(flatten)]
    pub run: RunLabel,
    pub elapsed_ms: u64,
    pub requests: u64,
}

impl Side {
    fn new(run: RunLabel, m: &Measurements) -> Self {
        Self {
            run,
            elapsed_ms: m.elapsed_ms,
            requests: m.calls.count,
        }
    }
}

#[derive(Clone, Serialize)]
pub struct Comparison {
    pub schema_version: u32,
    pub baseline: Side,
    pub current: Side,
    pub p50_ms: Delta,
    pub p95_ms: Delta,
    pub p99_ms: Delta,
    pub throughput_rps: Delta,
    pub error_rate_pct: Delta,
    pub protocol_violations: CountDelta,
    pub tool_error_rate_pct: Delta,
    pub initialize_success_rate_pct: Delta,
    pub operations: BTreeMap<String, OperationDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regression: Option<Regression>,
}

impl Comparison {
    /// `finished` is false for stopped, failed-to-start or otherwise partial current runs.
    pub fn new(
        baseline: &BaselineSummary,
        current_run: RunLabel,
        current: &Measurements,
        criteria: Option<&Criteria>,
        finished: bool,
    ) -> Self {
        let base = &baseline.measurements;
        let operations = base
            .operations
            .iter()
            .filter_map(|(name, b)| {
                let c = current.operations.get(name)?;
                Some((
                    name.clone(),
                    OperationDelta {
                        count: CountDelta::new(b.count, c.count),
                        p95_ms: Delta::relative(b.p95_ms, c.p95_ms),
                        error_rate_pct: Delta::absolute(b.error_rate_pct(), c.error_rate_pct()),
                    },
                ))
            })
            .collect();
        let mut comparison = Self {
            schema_version: 1,
            baseline: Side::new(baseline.run.clone(), base),
            current: Side::new(current_run, current),
            p50_ms: Delta::relative(base.calls.p50_ms, current.calls.p50_ms),
            p95_ms: Delta::relative(base.calls.p95_ms, current.calls.p95_ms),
            p99_ms: Delta::relative(base.calls.p99_ms, current.calls.p99_ms),
            throughput_rps: Delta::relative(base.throughput_rps(), current.throughput_rps()),
            error_rate_pct: Delta::absolute(
                base.calls.error_rate_pct(),
                current.calls.error_rate_pct(),
            ),
            protocol_violations: CountDelta::new(
                base.protocol_violations(),
                current.protocol_violations(),
            ),
            tool_error_rate_pct: Delta::absolute(
                base.tool_error_rate_pct(),
                current.tool_error_rate_pct(),
            ),
            initialize_success_rate_pct: Delta::absolute(
                base.initialize_success_rate_pct(),
                current.initialize_success_rate_pct(),
            ),
            operations,
            regression: None,
        };
        let complete = finished && current.calls.count != 0;
        comparison.regression = criteria.map(|c| c.evaluate(&comparison, complete));
        comparison
    }

    pub fn failure(&self) -> Option<String> {
        self.regression.as_ref().and_then(Regression::failure)
    }
}

impl fmt::Display for Comparison {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Baseline comparison: {:?} ({} requests) -> {:?} ({} requests)",
            self.baseline.run.name,
            self.baseline.requests,
            self.current.run.name,
            self.current.requests
        )?;
        let rows: [(&str, &Delta, usize, &str, &str); 7] = [
            ("p50", &self.p50_ms, 2, "ms", " ms"),
            ("p95", &self.p95_ms, 2, "ms", " ms"),
            ("p99", &self.p99_ms, 2, "ms", " ms"),
            ("throughput", &self.throughput_rps, 2, "req/s", " req/s"),
            ("error rate", &self.error_rate_pct, 2, "%", " pp"),
            ("tool error rate", &self.tool_error_rate_pct, 2, "%", " pp"),
            (
                "initialize success",
                &self.initialize_success_rate_pct,
                2,
                "%",
                " pp",
            ),
        ];
        for (label, d, p, unit, delta_unit) in rows {
            write!(
                f,
                "  {label:<20} {:>14} -> {:>14}  {}",
                value(d.baseline, p, unit),
                value(d.current, p, unit),
                signed(d.delta, p, delta_unit)
            )?;
            if let Some(change) = d.change_pct {
                write!(f, " ({change:+.1}%)")?;
            }
            writeln!(f)?;
        }
        let v = &self.protocol_violations;
        writeln!(
            f,
            "  {:<20} {:>14} -> {:>14}  {:+}",
            "protocol violations", v.baseline, v.current, v.delta
        )?;
        if let Some(regression) = &self.regression {
            writeln!(f, "Regression gate: {}", regression.status.label())?;
            for check in &regression.checks {
                writeln!(f, "  {check}")?;
            }
        }
        Ok(())
    }
}

/// `starling compare`: diff two saved report bundles offline.
#[derive(clap::Args)]
pub struct CompareArgs {
    /// Baseline summary.json, or a report directory containing one.
    #[arg(long, value_name = "PATH")]
    baseline: PathBuf,
    /// Current summary.json, or a report directory containing one.
    #[arg(long, value_name = "PATH")]
    current: PathBuf,
    /// Workload whose `baseline:` regression rules gate the exit status.
    #[arg(long, value_name = "WORKLOAD")]
    config: Option<PathBuf>,
    /// Print comparison JSON instead of the human summary.
    #[arg(long)]
    json: bool,
    /// Also write the comparison JSON to this new file.
    #[arg(long, value_name = "FILE")]
    output: Option<PathBuf>,
}

impl CompareArgs {
    pub fn run(self) -> Result<()> {
        let criteria = match &self.config {
            Some(path) => {
                let cfg = Config::read_with_auth(
                    path,
                    Default::default(),
                    &crate::auth::AuthOptions::default(),
                )?;
                Some(cfg.regression.ok_or_else(|| {
                    anyhow!(
                        "{} has no baseline section with regression rules",
                        path.display()
                    )
                })?)
            }
            None => None,
        };
        let baseline = load_baseline(&self.baseline)?;
        let current = read_summary(&self.current, "current")?;
        let comparison = Comparison::new(
            &baseline,
            current.run.clone(),
            &current.measurements,
            criteria.as_ref(),
            current.status == "completed",
        );
        let json = serde_json::to_vec_pretty(&comparison)?;
        if let Some(output) = &self.output {
            File::create_new(output)
                .and_then(|mut f| f.write_all(&json))
                .with_context(|| {
                    format!("writing {} (a new file is required)", output.display())
                })?;
        }
        let mut stdout = std::io::stdout().lock();
        if self.json {
            stdout.write_all(&json)?;
            writeln!(stdout)?;
        } else {
            write!(stdout, "{comparison}")?;
        }
        stdout.flush()?;
        match comparison.failure() {
            Some(reason) => bail!("{reason}"),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;
