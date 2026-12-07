use std::{collections::BTreeMap, fmt, num::NonZeroU64, str::FromStr};

use anyhow::{Result, ensure};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::Number;

use crate::metrics::{Outcome, Summary};

// Missing rules are optional; an explicitly null rule must not silently disable a gate.
pub(crate) fn specified<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Criteria {
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    error_rate: Option<Upper<Percent>>,
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    p95: Option<Upper<humantime::Duration>>,
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    p99: Option<Upper<humantime::Duration>>,
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    min_requests: Option<NonZeroU64>,
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    throughput: Option<Bound<Rate>>,
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    initialize_success_rate: Option<Bound<Percent>>,
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    protocol_violations: Option<Bound<u64>>,
    #[serde(
        default,
        deserialize_with = "specified",
        skip_serializing_if = "Option::is_none"
    )]
    tool_error_rate: Option<Upper<Percent>>,
}

#[derive(Clone, Copy)]
enum Comparison {
    Lt,
    Le,
    Eq,
    Ge,
    Gt,
}

impl Comparison {
    fn symbol(self) -> &'static str {
        match self {
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Eq => "==",
            Self::Ge => ">=",
            Self::Gt => ">",
        }
    }

    fn allows<T: PartialOrd>(self, actual: T, target: T) -> bool {
        match self {
            Self::Lt => actual < target,
            Self::Le => actual <= target,
            Self::Eq => actual == target,
            Self::Ge => actual >= target,
            Self::Gt => actual > target,
        }
    }
}

#[derive(Clone, Copy)]
struct Bound<T> {
    op: Comparison,
    value: T,
}

impl<T: FromStr> Bound<T>
where
    T::Err: fmt::Display,
{
    fn parse(text: &str, allowed: &[Comparison], default: Option<Comparison>) -> Result<Self> {
        let text = text.trim();
        let (op, value) = allowed
            .iter()
            .find_map(|op| text.strip_prefix(op.symbol()).map(|value| (*op, value)))
            .or_else(|| default.map(|op| (op, text)))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "expected {}",
                    allowed
                        .iter()
                        .map(|op| op.symbol())
                        .collect::<Vec<_>>()
                        .join(" or ")
                )
            })?;
        Ok(Self {
            op,
            value: value
                .trim()
                .parse()
                .map_err(|e: T::Err| anyhow::anyhow!("{e}"))?,
        })
    }
}

impl<T: fmt::Display> fmt::Display for Bound<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.op.symbol(), self.value)
    }
}

impl<T: fmt::Display> Serialize for Bound<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

#[derive(Clone, Copy)]
struct Rate(f64);

impl FromStr for Rate {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        const ERROR: &str = "expected a positive finite rate in req/s or /s";
        let value: f64 = s
            .strip_suffix("req/s")
            .or_else(|| s.strip_suffix("/s"))
            .ok_or(ERROR)?
            .trim_end()
            .parse()
            .map_err(|_| ERROR)?;
        (value.is_finite() && value > 0.0)
            .then_some(Self(value))
            .ok_or(ERROR)
    }
}

impl fmt::Display for Rate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} req/s", self.0)
    }
}

impl<'de> Deserialize<'de> for Bound<Rate> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::parse(
            &String::deserialize(d)?,
            &[Comparison::Ge, Comparison::Gt],
            None,
        )
        .map_err(de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for Bound<Percent> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::parse(
            &String::deserialize(d)?,
            &[Comparison::Ge, Comparison::Gt, Comparison::Eq],
            Some(Comparison::Eq),
        )
        .map_err(de::Error::custom)
    }
}

impl<'de> Deserialize<'de> for Bound<u64> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Count {
            Integer(u64),
            Expression(String),
        }
        match Count::deserialize(d)? {
            Count::Integer(value) => Ok(Self {
                op: if value == 0 {
                    Comparison::Eq
                } else {
                    Comparison::Le
                },
                value,
            }),
            Count::Expression(text) => Self::parse(
                &text,
                &[Comparison::Le, Comparison::Lt, Comparison::Eq],
                None,
            )
            .map_err(de::Error::custom),
        }
    }
}

#[derive(Clone, Copy)]
struct Upper<T> {
    inclusive: bool,
    bound: T,
}

impl<T> Upper<T> {
    fn allows<N: PartialOrd>(&self, actual: N, bound: N) -> bool {
        if self.inclusive {
            actual <= bound
        } else {
            actual < bound
        }
    }
}

impl<'de, T: FromStr> Deserialize<'de> for Upper<T>
where
    T::Err: fmt::Display,
{
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        let rest = text
            .trim()
            .strip_prefix('<')
            .ok_or_else(|| de::Error::custom("expected < or <="))?;
        let (inclusive, value) = rest.strip_prefix('=').map_or((false, rest), |s| (true, s));
        let value = value.trim();
        if value.ends_with(|c: char| c.is_ascii_digit()) {
            return Err(de::Error::custom("an explicit unit is required"));
        }
        Ok(Self {
            inclusive,
            bound: value.parse().map_err(de::Error::custom)?,
        })
    }
}

impl<T: fmt::Display> fmt::Display for Upper<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}",
            if self.inclusive { "<=" } else { "<" },
            self.bound
        )
    }
}

impl<T: fmt::Display> Serialize for Upper<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

#[derive(Clone, Copy)]
struct Percent(u32);

impl Percent {
    const SCALE: u32 = 1_000_000;

    fn ratio(
        self,
        numerator: u128,
        denominator: u128,
        allows: impl FnOnce(u128, u128) -> bool,
    ) -> (Option<Number>, bool) {
        let observed = (denominator != 0).then(|| 100.0 * numerator as f64 / denominator as f64);
        (
            observed.and_then(Number::from_f64),
            allows(
                numerator * 100 * u128::from(Self::SCALE),
                denominator * u128::from(self.0),
            ),
        )
    }
}

impl FromStr for Percent {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        const ERROR: &str = "expected 0-100% with at most six decimal places";
        let n = s.strip_suffix('%').ok_or(ERROR)?.trim_end();
        let (whole, frac) = n.split_once('.').unwrap_or((n, ""));
        if !whole.bytes().all(|b| b.is_ascii_digit())
            || !frac.bytes().all(|b| b.is_ascii_digit())
            || frac.len() > 6
            || n.ends_with('.')
        {
            return Err(ERROR);
        }
        let whole: u32 = whole.parse().map_err(|_| ERROR)?;
        if whole > 100 {
            return Err(ERROR);
        }
        let fraction = frac.bytes().fold(0u32, |v, b| v * 10 + u32::from(b - b'0'));
        let scaled = whole * Self::SCALE + fraction * 10u32.pow(6 - frac.len() as u32);
        (scaled <= 100 * Self::SCALE)
            .then_some(Self(scaled))
            .ok_or(ERROR)
    }
}

impl fmt::Display for Percent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}%", f64::from(self.0) / f64::from(Self::SCALE))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GateStatus {
    Passed,
    Failed,
    Incomplete,
}

impl GateStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Incomplete => "incomplete",
        }
    }
}

#[derive(Clone, Serialize)]
pub struct Check {
    pub metric: &'static str,
    expected: String,
    observed: Option<Number>,
    unit: &'static str,
    pub passed: Option<bool>,
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: expected {}, observed ", self.metric, self.expected)?;
        match &self.observed {
            Some(n) => write!(f, "{n} {}", self.unit),
            None => f.write_str("no samples"),
        }
    }
}

impl Check {
    pub fn verdict(&self) -> &'static str {
        match self.passed {
            Some(true) => "pass",
            Some(false) => "fail",
            None => "not evaluated",
        }
    }
}

#[derive(Clone, Serialize)]
pub struct GateResult {
    pub status: GateStatus,
    pub checks: Vec<Check>,
}

impl GateResult {
    pub fn failure(&self) -> Option<String> {
        match self.status {
            GateStatus::Passed => None,
            GateStatus::Failed => Some(format!(
                "performance gate failed: {}",
                self.checks
                    .iter()
                    .filter(|c| c.passed == Some(false))
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ")
            )),
            GateStatus::Incomplete => Some(
                "performance gate incomplete: a finished workload with request samples is required"
                    .into(),
            ),
        }
    }
}

impl Criteria {
    pub fn from_map<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Self>, D::Error> {
        struct Rules;
        impl<'de> de::Visitor<'de> for Rules {
            type Value = Criteria;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a mapping of performance assertions")
            }
            fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<Criteria, A::Error> {
                Criteria::deserialize(de::value::MapAccessDeserializer::new(map))
            }
        }
        d.deserialize_map(Rules).map(Some)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.error_rate.is_some()
                || self.p95.is_some()
                || self.p99.is_some()
                || self.min_requests.is_some()
                || self.throughput.is_some()
                || self.initialize_success_rate.is_some()
                || self.protocol_violations.is_some()
                || self.tool_error_rate.is_some(),
            "assert requires at least one of error_rate, p95, p99, min_requests, throughput, initialize_success_rate, protocol_violations or tool_error_rate"
        );
        Ok(())
    }

    pub fn evaluate(
        &self,
        calls: &Summary,
        operations: &BTreeMap<String, Summary>,
        elapsed_ms: u64,
        finished: bool,
    ) -> GateResult {
        let complete = finished && calls.count != 0;
        let mut checks = Vec::new();
        let mut record = |metric, expected, observed: Option<Number>, unit, met| {
            let passed = (complete && observed.is_some()).then_some(met);
            checks.push(Check {
                metric,
                expected,
                observed,
                unit,
                passed,
            });
        };
        if let Some(limit) = self.error_rate {
            // Compare integer ratios, not the percentage rounded for human display.
            let (observed, met) =
                limit
                    .bound
                    .ratio(calls.failed.into(), calls.count.into(), |a, b| {
                        limit.allows(a, b)
                    });
            record("error_rate", limit.to_string(), observed, "%", met);
        }
        for (metric, limit, ms) in [
            ("p95", self.p95, calls.p95_ms),
            ("p99", self.p99, calls.p99_ms),
        ] {
            if let Some(limit) = limit {
                let met = ms
                    .is_some_and(|v| limit.allows(v, limit.bound.as_nanos() as f64 / 1_000_000.0));
                record(
                    metric,
                    limit.to_string(),
                    ms.and_then(Number::from_f64),
                    "ms",
                    met,
                );
            }
        }
        if let Some(min) = self.min_requests {
            record(
                "min_requests",
                format!(">= {min}"),
                Some(calls.count.into()),
                "requests",
                calls.count >= min.get(),
            );
        }
        if let Some(limit) = self.throughput {
            let rate = (complete && elapsed_ms > 0)
                .then(|| calls.count as f64 / (elapsed_ms as f64 / 1000.0));
            record(
                "throughput",
                limit.to_string(),
                rate.and_then(Number::from_f64),
                "req/s",
                rate.is_some_and(|v| limit.op.allows(v, limit.value.0)),
            );
        }
        if let Some(limit) = self.initialize_success_rate {
            let (success, total) = Self::totals(
                operations
                    .iter()
                    .filter(|(k, _)| matches!(k.as_str(), "initialize" | "server/discover"))
                    .map(|(_, s)| s),
                Outcome::Success,
            );
            let (observed, met) = limit
                .value
                .ratio(success, total, |a, b| limit.op.allows(a, b));
            record(
                "initialize_success_rate",
                limit.to_string(),
                observed,
                "%",
                met,
            );
        }
        if let Some(limit) = self.protocol_violations {
            let violations: u64 = operations
                .values()
                .flat_map(|s| {
                    [Outcome::Protocol, Outcome::ProtocolVersion]
                        .iter()
                        .filter_map(|k| s.outcomes.get(k))
                })
                .sum();
            record(
                "protocol_violations",
                limit.to_string(),
                Some(violations.into()),
                "violations",
                limit.op.allows(violations, limit.value),
            );
        }
        if let Some(limit) = self.tool_error_rate {
            let (errors, total) = Self::totals(
                operations
                    .iter()
                    .filter(|(k, _)| k.starts_with("tools/call/"))
                    .map(|(_, s)| s),
                Outcome::ToolError,
            );
            let (observed, met) = limit.bound.ratio(errors, total, |a, b| limit.allows(a, b));
            record("tool_error_rate", limit.to_string(), observed, "%", met);
        }
        let status = if checks.iter().any(|c| c.passed.is_none()) {
            GateStatus::Incomplete
        } else if checks.iter().any(|c| c.passed == Some(false)) {
            GateStatus::Failed
        } else {
            GateStatus::Passed
        };
        GateResult { status, checks }
    }

    fn totals<'a>(summaries: impl Iterator<Item = &'a Summary>, outcome: Outcome) -> (u128, u128) {
        summaries.fold((0, 0), |(matches, count), s| {
            (
                matches + u128::from(s.outcomes.get(&outcome).copied().unwrap_or(0)),
                count + u128::from(s.count),
            )
        })
    }
}
