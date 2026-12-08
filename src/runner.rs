use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use futures_util::{
    FutureExt,
    future::{Either, select},
    stream::{FuturesUnordered, StreamExt},
};
use serde::Serialize;
use thread_aware::unaware;

use crate::{
    acceptance::{Criteria, GateResult},
    compare::{Comparison, Measurements},
    config::{Config, MAX_DURATION, Method, Protocol, RunMode, StartOptions, Task},
    mcp::Session,
    metrics::{Metrics, Outcome, Point, Summary},
    report,
    rt::{self, CancelToken, Interval, WatchReceiver, WatchSender, watch_channel},
    telemetry::Telemetry,
    upstream_conformance::UpstreamConformance,
};

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ready,
    Running,
    Stopping,
    Completed,
    Stopped,
    Failed,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Completed => "completed",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
        }
    }

    pub fn terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Stopped | Self::Failed)
    }
}

#[derive(Clone, Serialize)]
pub struct RunInfo {
    pub name: String,
    pub mode: RunMode,
    pub report_formats: BTreeSet<report::Format>,
    pub target_origin: String,
    pub protocol: &'static str,
    pub protocol_revisions: &'static [crate::config::Standard],
    pub endpoint: String,
    pub endpoint_names: Vec<String>,
    pub duration_ms: u64,
    pub max_duration_ms: u64,
    pub bucket_secs: u64,
    pub users: u32,
    pub threads: usize,
    pub wait_ms: u64,
    pub timeout_ms: u64,
    pub seed: u64,
    pub requests: Vec<String>,
    #[serde(rename = "assert", skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<Criteria>,
    #[serde(rename = "baseline", skip_serializing_if = "Option::is_none")]
    pub regression: Option<crate::compare::Criteria>,
}

impl From<&Config> for RunInfo {
    fn from(cfg: &Config) -> Self {
        Self {
            name: cfg.run.name.clone(),
            mode: cfg.run.mode,
            report_formats: cfg.report.formats.clone(),
            target_origin: cfg.target.endpoint().origin().ascii_serialization(),
            protocol: cfg.target.protocol.as_str(),
            protocol_revisions: Protocol::REVISIONS,
            endpoint: cfg
                .target
                .selected
                .as_deref()
                .unwrap_or("default")
                .to_owned(),
            endpoint_names: cfg.target.endpoints.keys().cloned().collect(),
            duration_ms: cfg.run.duration.as_millis() as u64,
            max_duration_ms: MAX_DURATION.as_millis() as u64,
            bucket_secs: Metrics::bucket_secs(cfg.run.duration),
            users: cfg.load.users,
            threads: cfg.load.threads,
            wait_ms: cfg.load.wait.as_millis() as u64,
            timeout_ms: cfg.load.timeout.as_millis() as u64,
            seed: cfg.run.seed,
            requests: cfg.tasks.iter().map(|t| t.operation()).collect(),
            acceptance: cfg.acceptance,
            regression: cfg.regression,
        }
    }
}

#[derive(Clone, Serialize)]
pub struct Overview {
    pub schema_version: u32,
    pub sequence: u64,
    pub run: RunInfo,
    pub status: Status,
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<GateResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comparison: Option<Comparison>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_conformance: Option<UpstreamConformance>,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_interval: Option<Point>,
    pub sessions: u32,
    pub in_flight: u32,
    pub protocols: BTreeSet<String>,
    pub calls: Summary,
    pub operations: BTreeMap<String, Summary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub assertions: Vec<CaseCheck>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseStatus {
    Pending,
    Passed,
    Failed,
    NotRun,
}

#[derive(Clone, Serialize)]
pub struct CaseCheck {
    pub operation: String,
    pub title: String,
    pub expected: String,
    pub status: CaseStatus,
    pub passed: u64,
    pub failed: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failure_kinds: Vec<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_match_rank: Option<usize>,
}

impl CaseCheck {
    fn observed(
        task: &Task,
        operations: &BTreeMap<String, Summary>,
        ranks: &BTreeMap<String, usize>,
        finished: bool,
    ) -> Self {
        let operation = task.operation();
        let (count, failed) = operations
            .get(&operation)
            .map_or((0, 0), |s| (s.count, s.failed));
        let failure_kinds = operations
            .get(&operation)
            .iter()
            .flat_map(|s| s.outcomes.keys().copied())
            .filter(|outcome| *outcome != Outcome::Success)
            .collect();
        let status = match (count, failed, finished) {
            (_, 1.., _) => CaseStatus::Failed,
            (1.., _, _) => CaseStatus::Passed,
            (0, _, true) => CaseStatus::NotRun,
            _ => CaseStatus::Pending,
        };
        let expected = match (&task.assert_match, &task.assert_exists) {
            (Some(a), Some(_)) => format!("{}; required field exists", a.label),
            (Some(a), None) => a.label.clone(),
            (None, Some(_)) => "Required result field exists".into(),
            (None, None) => "MCP request succeeds".into(),
        };
        Self {
            title: task
                .title
                .clone()
                .or_else(|| task.name.clone())
                .unwrap_or_else(|| operation.clone()),
            expected,
            status,
            passed: count - failed,
            failed,
            failure_kinds,
            first: task.assert_match.as_ref().map(|a| a.first),
            last_match_rank: ranks.get(&operation).copied(),
            operation,
        }
    }
}

#[derive(Clone, Serialize)]
pub struct Frame {
    #[serde(flatten)]
    pub view: Overview,
    pub series: Vec<Point>,
}

struct State {
    status: Status,
    started: Option<Instant>,
    stopped_by_user: bool,
    failure: Option<String>,
    sessions: u32,
    in_flight: u32,
    protocols: BTreeSet<String>,
    sequence: u64,
    metrics: Metrics,
    match_ranks: BTreeMap<String, usize>,
}

impl State {
    fn elapsed(&self) -> Duration {
        self.started.map_or(Duration::ZERO, |t| t.elapsed())
    }

    fn frame(&mut self, cfg: &Config, finish: bool) -> Frame {
        let elapsed = self.elapsed();
        self.metrics.seal(elapsed, finish);
        let (calls, operations) = self.metrics.summarize();
        let elapsed_ms = elapsed.as_millis() as u64;
        let (acceptance, comparison) = if finish {
            self.finalize(&calls, &operations, elapsed_ms, cfg)
        } else {
            (None, None)
        };
        self.sequence += 1;
        let assertions = cfg
            .tasks
            .iter()
            .filter(|t| {
                cfg.run.mode == RunMode::Once
                    || t.assert_match.is_some()
                    || t.assert_exists.is_some()
            })
            .map(|t| CaseCheck::observed(t, &operations, &self.match_ranks, finish))
            .collect();
        Frame {
            view: Overview {
                schema_version: 1,
                sequence: self.sequence,
                run: cfg.into(),
                status: self.status,
                reason: self.failure.clone(),
                acceptance,
                comparison,
                upstream_conformance: cfg.upstream_conformance.as_deref().cloned(),
                elapsed_ms,
                open_interval: if finish {
                    None
                } else {
                    self.metrics.open_interval(elapsed)
                },
                sessions: self.sessions,
                in_flight: self.in_flight,
                protocols: self.protocols.clone(),
                calls,
                operations,
                assertions,
            },
            series: self.metrics.series.clone(),
        }
    }

    fn finalize(
        &mut self,
        calls: &Summary,
        operations: &BTreeMap<String, Summary>,
        elapsed_ms: u64,
        cfg: &Config,
    ) -> (Option<GateResult>, Option<Comparison>) {
        if cfg.run.mode == RunMode::Once
            && self.failure.is_none()
            && calls.count < cfg.tasks.len() as u64
        {
            self.failure = Some(format!(
                "once run incomplete: executed {} of {} cases",
                calls.count,
                cfg.tasks.len()
            ));
        }
        let finished = !self.stopped_by_user && self.failure.is_none();
        let gate = cfg
            .acceptance
            .as_ref()
            .map(|c| c.evaluate(calls, operations, elapsed_ms, finished));
        let comparison = cfg.baseline.as_deref().map(|baseline| {
            Comparison::new(
                baseline,
                cfg.into(),
                &Measurements::observed(elapsed_ms, calls, operations),
                cfg.regression.as_ref(),
                finished,
            )
        });
        if self.failure.is_none() {
            self.failure = if calls.failed > 0 {
                Some("one or more workload requests failed".into())
            } else if !self.stopped_by_user && calls.count == 0 {
                Some("no workload requests completed before the deadline".into())
            } else {
                gate.as_ref()
                    .and_then(GateResult::failure)
                    .or_else(|| comparison.as_ref().and_then(Comparison::failure))
                    .or_else(|| {
                        cfg.upstream_conformance
                            .as_deref()
                            .filter(|_| cfg.upstream_gate)
                            .and_then(UpstreamConformance::failure)
                    })
            };
        }
        self.status = if self.failure.is_some() {
            Status::Failed
        } else if self.stopped_by_user {
            Status::Stopped
        } else {
            Status::Completed
        };
        (gate, comparison)
    }
}

pub struct Run {
    pub telemetry: Arc<Telemetry>,
    defaults: Config,
    active: OnceLock<Config>,
    state: Mutex<State>,
    feed: WatchSender<Arc<Frame>>,
    start_signal: CancelToken,
    stop_signal: CancelToken,
}

impl Run {
    pub fn new(cfg: Config, telemetry: Arc<Telemetry>) -> Arc<Self> {
        let mut state = State {
            status: Status::Ready,
            started: None,
            stopped_by_user: false,
            failure: None,
            sessions: 0,
            in_flight: 0,
            protocols: BTreeSet::new(),
            sequence: 0,
            metrics: Metrics::new(cfg.run.duration),
            match_ranks: BTreeMap::new(),
        };
        let (feed, _) = watch_channel(Arc::new(state.frame(&cfg, false)));
        Arc::new(Self {
            telemetry,
            defaults: cfg,
            active: OnceLock::new(),
            state: Mutex::new(state),
            feed,
            start_signal: CancelToken::new(),
            stop_signal: CancelToken::new(),
        })
    }

    pub fn config(&self) -> &Config {
        self.active.get().unwrap_or(&self.defaults)
    }

    pub fn subscribe(&self) -> WatchReceiver<Arc<Frame>> {
        self.feed.subscribe()
    }

    pub fn snapshot(&self) -> Arc<Frame> {
        self.feed.borrow().clone()
    }

    fn publish(&self, state: &mut State) {
        self.feed
            .send_replace(Arc::new(state.frame(self.config(), false)));
    }

    pub fn start(&self, options: StartOptions) -> Result<bool> {
        let mut state = self.state.lock().unwrap();
        if state.status != Status::Ready {
            return Ok(false);
        }
        let cfg = self.defaults.clone().with_options(options)?;
        state.metrics = Metrics::new(cfg.run.duration);
        assert!(self.active.set(cfg).is_ok(), "ready run already configured");
        state.status = Status::Running;
        state.started = Some(Instant::now());
        self.publish(&mut state);
        self.start_signal.cancel();
        Ok(true)
    }

    pub fn stop(&self) -> bool {
        self.halt(true, None)
    }

    fn halt(&self, by_user: bool, failure: Option<String>) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.status.terminal() {
            return false;
        }
        if state.failure.is_none() && failure.is_some() {
            state.failure = failure;
        } else if state.status == Status::Stopping {
            return false;
        }
        state.status = Status::Stopping;
        state.stopped_by_user |= by_user;
        self.publish(&mut state);
        self.stop_signal.cancel();
        self.start_signal.cancel();
        true
    }

    async fn measured<T>(
        &self,
        key: &str,
        _workload_method: Option<Method>,
        op: impl Future<Output = Result<T, Outcome>>,
    ) -> Option<Result<T, Outcome>> {
        let start = {
            let mut s = self.state.lock().unwrap();
            if s.status != Status::Running || s.elapsed() >= self.config().run.duration {
                return None;
            }
            s.in_flight += 1;
            Instant::now()
        };
        let result = rt::timeout(self.config().load.timeout, op)
            .await
            .unwrap_or(Err(Outcome::Timeout));
        let latency = start.elapsed();
        let outcome = result.as_ref().err().copied().unwrap_or(Outcome::Success);
        {
            let mut s = self.state.lock().unwrap();
            s.in_flight -= 1;
            let at = s.elapsed();
            s.metrics.record(key, at, latency, outcome);
        }
        #[cfg(feature = "otlp")]
        if let Some(method) = _workload_method {
            self.telemetry.request(method, outcome, latency);
        }
        Some(result)
    }

    async fn worker(&self, id: u32) {
        let cfg = self.config();
        let startup = cfg.target.protocol.startup_operation();
        let session = match self
            .measured(
                startup,
                None,
                Session::open(&cfg.target, &cfg.tasks, cfg.load.timeout),
            )
            .await
        {
            None => return,
            Some(Ok(s)) => s,
            Some(Err(e)) => {
                let reason = if e == Outcome::ProtocolVersion {
                    format!(
                        "{startup} failed: no compatible MCP revision for requested protocol {}",
                        cfg.target.protocol.as_str()
                    )
                } else {
                    format!("{startup} failed: {}", e.label())
                };
                self.halt(false, Some(reason));
                return;
            }
        };
        {
            let mut s = self.state.lock().unwrap();
            s.sessions += 1;
            s.protocols.insert(session.version());
        }
        let discovery = if cfg.tasks.iter().any(|t| t.tool.is_some()) {
            self.measured("tools/list", None, session.discover(&cfg.tasks))
                .await
        } else {
            Some(Ok(()))
        };
        match discovery {
            Some(Ok(())) => self.call_loop(id, &session).await,
            Some(Err(e)) => {
                self.halt(false, Some(format!("tools/list failed: {}", e.label())));
            }
            None => (),
        }
        let result = session.close(cfg.load.timeout).await;
        self.state.lock().unwrap().sessions -= 1;
        if let Err(e) = result {
            self.halt(false, Some(format!("session close failed: {}", e.label())));
        }
    }

    async fn call_loop(&self, id: u32, session: &Session) {
        let cfg = self.config();
        let mut rng = fastrand::Rng::with_seed(cfg.run.seed.wrapping_add(u64::from(id)));
        let mut assigned = (id as usize..cfg.tasks.len())
            .step_by(cfg.load.users as usize)
            .peekable();
        loop {
            let task = match cfg.run.mode {
                RunMode::Weighted => cfg.pick(&mut rng),
                RunMode::Once => match assigned.next() {
                    Some(i) => &cfg.tasks[i],
                    None => break,
                },
            };
            let key = task.operation();
            match self
                .measured(&key, Some(task.method), session.call(task))
                .await
            {
                None => break,
                Some(Err(e @ (Outcome::Auth | Outcome::Transport | Outcome::Timeout))) => {
                    self.halt(false, Some(format!("{} failed: {}", key, e.label())));
                    break;
                }
                Some(Ok(Some(rank))) => {
                    self.state.lock().unwrap().match_ranks.insert(key, rank);
                }
                _ => (),
            }
            if cfg.run.mode == RunMode::Once && assigned.peek().is_none() {
                break;
            }
            if !cfg.load.wait.is_zero() {
                let cancelled = self.stop_signal.cancelled();
                let wait = rt::sleep(cfg.load.wait);
                futures_util::pin_mut!(cancelled, wait);
                if matches!(select(cancelled, wait).await, Either::Left(_)) {
                    break;
                }
            }
        }
    }

    async fn drive(self: &Arc<Self>, cx: arty::task::Context, start: Instant) {
        let mut workers = FuturesUnordered::new();
        let cfg = self.config();
        let users = if cfg.run.mode == RunMode::Once {
            cfg.load.users.min(cfg.tasks.len() as u32)
        } else {
            cfg.load.users
        };
        let threads: Vec<_> = cx.control().workers().collect();
        for id in 0..users {
            let target = &threads[(id as usize) % threads.len()];
            workers.push(cx.scheduler().spawn_at(
                target,
                unaware((self.clone(), id)),
                |data| async move {
                    let (run, id) = data.into_inner();
                    run.worker(id).await;
                },
            ));
        }
        let second = Duration::from_secs(1);
        let mut timer = Interval::at(start + second, second);
        let deadline = start + self.config().run.duration;
        while !workers.is_empty() {
            let wait_deadline = async {
                if self.stop_signal.is_cancelled() {
                    std::future::pending::<()>().await;
                } else {
                    rt::sleep_until(deadline).await;
                }
            }
            .fuse();
            let tick = timer.tick().fuse();
            futures_util::pin_mut!(wait_deadline, tick);
            futures_util::select! {
                _ = tick => self.publish(&mut self.state.lock().unwrap_or_else(|e| e.into_inner())),
                _ = wait_deadline => {
                    self.halt(false, None);
                }
                task = workers.select_next_some() => if task.is_err() {
                    self.halt(false, Some("worker terminated unexpectedly".into()));
                }
            }
        }
    }

    pub async fn execute(self: Arc<Self>, directory: PathBuf) -> Result<Arc<Frame>> {
        self.start_signal.cancelled().await;
        let start = self.state.lock().unwrap().started;
        let trace = start
            .map(|_| self.telemetry.start_run())
            .unwrap_or_default();
        if let Some(start) = start {
            let run = self.clone();
            let (done_tx, done_rx) = async_channel::bounded(1);
            // Run the dedicated workload Arty runtime on its own non-Arty supervisor thread
            // so `Runtime::stop` never executes from inside an Arty worker thread.
            let spawned = std::thread::Builder::new()
                .name("starling-load-sup".into())
                .spawn(move || {
                    let outcome = (|| -> Result<(), String> {
                        let runtime = rt::build_runtime("starling-load", run.config().load.threads)
                            .map_err(|_| "could not create workload threads".to_owned())?;
                        let start = if run.stop_signal.is_cancelled() {
                            start
                        } else {
                            let now = Instant::now();
                            run.state.lock().unwrap_or_else(|e| e.into_inner()).started = Some(now);
                            now
                        };
                        let drive_res = if run.stop_signal.is_cancelled() {
                            Ok(())
                        } else {
                            runtime
                                .scheduler()
                                .block_on(move |cx| async move { run.drive(cx, start).await })
                        };
                        let stop_res = runtime.stop();
                        if drive_res.is_err() || stop_res.is_err() {
                            return Err("workload runtime terminated unexpectedly".to_owned());
                        }
                        Ok(())
                    })();
                    let _ = done_tx.send_blocking(outcome);
                });
            match spawned {
                Ok(_) => match done_rx.recv().await {
                    Ok(Ok(())) => (),
                    Ok(Err(reason)) => {
                        self.halt(false, Some(reason));
                    }
                    Err(_) => {
                        self.halt(
                            false,
                            Some("workload runtime terminated unexpectedly".into()),
                        );
                    }
                },
                Err(_) => {
                    self.halt(false, Some("could not create workload threads".into()));
                }
            }
        }
        let mut frame = self.state.lock().unwrap().frame(self.config(), true);
        // Publish terminal success only after the offline report is readable.
        let frame = match report::write(&directory, &frame) {
            Ok(()) => Arc::new(frame),
            Err(error) => {
                frame.view.status = Status::Failed;
                frame.view.reason = Some("report persistence failed".into());
                self.telemetry.finish_run(
                    trace,
                    Status::Failed,
                    frame.view.calls.count,
                    frame.view.calls.failed,
                );
                self.feed.send_replace(Arc::new(frame));
                return Err(error).context("writing report bundle");
            }
        };
        self.telemetry.finish_run(
            trace,
            frame.view.status,
            frame.view.calls.count,
            frame.view.calls.failed,
        );
        self.feed.send_replace(frame.clone());
        Ok(frame)
    }
}
