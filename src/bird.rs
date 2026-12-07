use std::{
    future::{Future, pending},
    net::SocketAddr,
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use arty::task::Scheduler;
use async_net::TcpListener;
use async_process::Command;
use bytesbuf::{BytesView, mem::GlobalPool};
use clap::Args;
use fetch::HttpClient;
use futures_util::{
    FutureExt,
    future::{Either, select},
    stream::{FuturesUnordered, StreamExt},
};
use http::header;
use prost::Message as _;
use url::{Host, Url};

use crate::{
    config::{Config, Protocol, StartOptions, cli_millis},
    fixture,
    flock::{
        CHECK_IN_PATH, Credentials, PROTOBUF_CONTENT_TYPE, RPC_CODE_HEADER, RpcCode, RpcStatus,
        bird_id,
        rpc::{Heartbeat, Receipt},
    },
    net::{
        http_client::{ClientOptions, build_fetch_client},
        mtls_client_config,
    },
    report,
    rt::{self, CancelToken, Interval},
    runner::Run,
    telemetry::{Level, Telemetry},
};

#[derive(Args)]
pub struct Bird {
    /// Public, unique name shown in the flock.
    #[arg(long, value_parser = bird_id)]
    pub(super) id: String,
    /// Controller's telemetry URL (not the dashboard URL).
    #[arg(long)]
    home: Url,
    /// Run one locally supplied workload. Without this or --demo the bird is idle.
    #[arg(long, conflicts_with = "demo")]
    config: Option<PathBuf>,
    /// Select a named endpoint from the locally supplied workload.
    #[arg(long, requires = "config")]
    endpoint: Option<String>,
    /// Require an MCP revision for this bird's workload, or "auto" to negotiate.
    #[arg(long, value_name = "REVISION")]
    protocol: Option<Protocol>,
    /// Override this bird's per-user pause; 0 disables it.
    #[arg(long = "wait", value_name = "TIME", value_parser = cli_millis, allow_negative_numbers = true)]
    wait_ms: Option<u64>,
    /// Exercise only this bird's own ephemeral local fixture.
    #[arg(long)]
    demo: bool,
    #[arg(long, hide = true, requires = "demo")]
    supervised: bool,
    /// A new directory for the local report.
    #[arg(long)]
    report: Option<PathBuf>,
    /// Workload report formats to save (repeat or comma-separate).
    #[arg(
        long = "format",
        value_name = "FORMAT",
        value_enum,
        value_delimiter = ','
    )]
    report_formats: Option<Vec<report::Format>>,
    #[command(flatten)]
    auth: crate::auth::AuthOptions,
}

pub(crate) struct FlockClient {
    origin: String,
    client: HttpClient,
    timeout: Duration,
}

impl FlockClient {
    pub(crate) fn connect(home: &Url) -> Result<Self> {
        ensure!(
            home.host().is_some()
                && home.username().is_empty()
                && home.password().is_none()
                && home.path() == "/"
                && home.query().is_none()
                && home.fragment().is_none(),
            "--home must be a telemetry origin without credentials, path, query, or fragment"
        );
        let local = matches!(home.host(), Some(Host::Ipv4(ip)) if ip.is_loopback())
            || matches!(home.host(), Some(Host::Ipv6(ip)) if ip.is_loopback());
        let timeout = Duration::from_secs(2);
        let mut options = match (home.scheme(), Credentials::from_env()?) {
            ("https", Some(c)) => {
                let tls = mtls_client_config(&c.ca_pem, &c.cert_pem, &c.key_pem)?;
                ClientOptions::with_tls(tls, timeout, 4096)
            }
            ("http", None) if local => ClientOptions::plaintext(timeout, 4096),
            _ => bail!(
                "bird telemetry requires HTTPS and mutual TLS (plain HTTP is only allowed on numeric loopback without credentials)"
            ),
        };
        options.max_error_body_bytes = 1024;
        Ok(Self {
            origin: home.origin().ascii_serialization(),
            client: build_fetch_client(options),
            timeout,
        })
    }

    pub(crate) async fn post_proto(&self, path: &str, body: &[u8]) -> Result<(), RpcStatus> {
        let url = format!("{}{path}", self.origin);
        let req = self
            .client
            .post(url.as_str())
            .header(header::CONTENT_TYPE, PROTOBUF_CONTENT_TYPE)
            .bytes(BytesView::copied_from_slice(body, &GlobalPool::new()));
        let resp = match rt::timeout(self.timeout, req.fetch()).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(_)) => return Err(RpcStatus::unavailable("could not reach telemetry hub")),
            Err(_) => return Err(RpcStatus::deadline_exceeded("telemetry request timed out")),
        };
        let status = resp.status();
        let code_hdr = resp
            .headers()
            .get(RPC_CODE_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let bytes = match rt::timeout(self.timeout, resp.into_body().into_bytes()).await {
            Ok(Ok(b)) => b.to_bytes(),
            Ok(Err(_)) => return Err(RpcStatus::unavailable("failed reading telemetry response")),
            Err(_) => return Err(RpcStatus::deadline_exceeded("telemetry response timed out")),
        };
        if status.is_success() {
            Receipt::decode(bytes.as_ref())
                .map_err(|_| RpcStatus::new(RpcCode::Internal, "invalid receipt protobuf"))?;
            return Ok(());
        }
        let code = RpcCode::from_str_or_status(code_hdr.as_deref(), status);
        let msg = String::from_utf8_lossy(&bytes).trim().to_owned();
        Err(RpcStatus::new(
            code,
            if msg.is_empty() {
                status.to_string()
            } else {
                msg
            },
        ))
    }
}

struct Reporter {
    telemetry: Arc<Telemetry>,
    id: String,
    incarnation: u64,
    sequence: u64,
    client: FlockClient,
}

impl Reporter {
    async fn send(&mut self, run: Option<&Arc<Run>>) -> Result<(), RpcStatus> {
        self.sequence += 1;
        let frame = run.map(|r| r.snapshot());
        let view = frame.as_ref().map(|f| &f.view);
        let payload = Heartbeat {
            bird_id: self.id.clone(),
            incarnation: self.incarnation,
            sequence: self.sequence,
            pid: std::process::id(),
            state: view.map_or("idle", |v| v.status.label()).into(),
            requests: view.map_or(0, |v| v.calls.count),
            failed: view.map_or(0, |v| v.calls.failed),
            sessions: view.map_or(0, |v| v.sessions),
            in_flight: view.map_or(0, |v| v.in_flight),
            p95_ms: view.and_then(|v| v.calls.p95_ms),
        }
        .encode_to_vec();
        self.client.post_proto(CHECK_IN_PATH, &payload).await
    }

    async fn observe(
        mut self,
        scheduler: Scheduler,
        work: Option<(Arc<Run>, PathBuf)>,
        signal: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        let run = work.as_ref().map(|(r, _)| r);
        self.send(run)
            .await
            .context("registering bird with the telemetry controller")?;
        self.telemetry.event(Level::Info, "bird_connected");
        println!("Bird {} connected (PID {}).", self.id, std::process::id());
        if let Some(run) = run {
            run.start(StartOptions::default())?;
        }
        // A slow telemetry acknowledgement must not delay dispatch, draining or persistence.
        let job = work.as_ref().map(|(r, dir)| {
            let r = r.clone();
            let dir = dir.clone();
            scheduler.spawn(move |_| r.execute(dir))
        });
        let execute = async move {
            match job {
                Some(task) => task.await.context("bird workload task terminated")?,
                None => pending().await,
            }
        }
        .fuse();
        let signal = signal.fuse();
        futures_util::pin_mut!(execute, signal);
        let mut tick = Interval::new(Duration::from_secs(1));
        let mut last_ack = Instant::now();
        let mut lost = false;
        let mut finished = false;
        let result = loop {
            futures_util::select! {
                event = signal => break event,
                result = execute => {
                    finished = true;
                    match result.and_then(|frame| crate::finish(&work.as_ref().expect("active workload").1, &frame)) {
                        Ok(()) => tick.reset_immediately(),
                        Err(err) => break Err(err),
                    }
                }
                _ = tick.tick().fuse() => match self.send(run).await {
                    Ok(()) => {
                        if lost { self.telemetry.event(Level::Info, "bird_reconnected"); }
                        lost = false;
                        last_ack = Instant::now();
                    }
                    Err(err) if matches!(err.code(), RpcCode::Unavailable | RpcCode::DeadlineExceeded | RpcCode::Cancelled)
                        && last_ack.elapsed() < Duration::from_secs(30) => {
                        if !lost { self.telemetry.event(Level::Warn, "bird_contact_lost"); }
                        lost = true;
                    }
                    Err(err) => break Err(anyhow::Error::from(err).context("bird telemetry failed")),
                }
            }
        };
        let result = if !finished && let Some((run, dir)) = &work {
            run.stop();
            // Report the drained verdict to the controller even if local acceptance failed.
            execute
                .await
                .and_then(|frame| crate::finish(dir, &frame))
                .and(result)
        } else {
            result
        };
        if let Err(e) = self.send(run).await {
            self.telemetry
                .event(Level::Error, "bird_final_heartbeat_failed");
            result?;
            return Err(e).context("sending final bird telemetry");
        }
        result
    }
}

impl Bird {
    pub async fn run(
        self,
        scheduler: Scheduler,
        signal: impl Future<Output = Result<()>>,
        telemetry: Arc<Telemetry>,
    ) -> Result<()> {
        let signal = async move {
            if self.supervised {
                let (send, eof) = async_channel::bounded(1);
                std::thread::Builder::new()
                    .name("supervisor-pipe".into())
                    .spawn(move || {
                        let _ = send.send_blocking(std::io::Read::read(
                            &mut std::io::stdin(),
                            &mut [0u8; 1],
                        ));
                    })
                    .context("watching the parent process")?;
                let recv = eof.recv();
                futures_util::pin_mut!(signal, recv);
                match select(signal, recv).await {
                    Either::Left((res, _)) => res,
                    Either::Right((res, _)) => {
                        ensure!(res?? == 0, "unexpected supervisor input");
                        Ok(())
                    }
                }
            } else {
                signal.await
            }
        };
        ensure!(
            (self.report.is_none()
                && self.report_formats.is_none()
                && self.wait_ms.is_none()
                && self.protocol.is_none())
                || self.demo
                || self.config.is_some(),
            "--wait, --report, --format and --protocol require a local workload (--demo or --config)"
        );
        ensure!(
            !self.auth.is_set() || self.config.is_some(),
            "--bearer-env and --auth-origin require --config"
        );
        let reporter = Reporter {
            telemetry: telemetry.clone(),
            client: FlockClient::connect(&self.home)?,
            id: self.id,
            incarnation: fastrand::u64(1..=u64::MAX),
            sequence: 0,
        };
        if self.demo {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
            let cfg = Config::demo(
                listener.local_addr()?,
                StartOptions {
                    report_formats: self.report_formats,
                    users: Some(1),
                    threads: Some(1),
                    protocol: self.protocol,
                    wait_ms: self.wait_ms,
                    duration_ms: Some(15000),
                    ..Default::default()
                },
            )?;
            let job = (Run::new(cfg, telemetry), report::reserve(self.report)?);
            fixture::alongside(
                scheduler.clone(),
                listener,
                reporter.observe(scheduler, Some(job), signal),
            )
            .await
        } else {
            let job = self
                .config
                .map(|path| -> Result<_> {
                    let mut cfg = Config::read_with_auth(
                        &path,
                        StartOptions {
                            report_formats: self.report_formats,
                            endpoint: self.endpoint,
                            protocol: self.protocol,
                            wait_ms: self.wait_ms,
                            ..Default::default()
                        },
                        &self.auth,
                    )?;
                    cfg.resolve_auth()?;
                    Ok((Run::new(cfg, telemetry), report::reserve(self.report)?))
                })
                .transpose()?;
            reporter.observe(scheduler, job, signal).await
        }
    }
}

pub type DemoChildren =
    FuturesUnordered<arty::task::JoinHandle<std::io::Result<std::process::ExitStatus>>>;

pub fn spawn_demos(
    scheduler: &Scheduler,
    count: u8,
    home: &str,
    address: SocketAddr,
    report_dir: &std::path::Path,
    config: &Config,
    stop: CancelToken,
) -> Result<DemoChildren> {
    let children = FuturesUnordered::new();
    if count == 0 {
        return Ok(children);
    }
    ensure!(
        address.ip().is_loopback() && home.starts_with("http://"),
        "launch demo birds only on a plaintext loopback hub; start certified birds independently for TLS"
    );
    let exe = std::env::current_exe()?;
    let wait = humantime::format_duration(config.load.wait).to_string();
    for n in 1..=count {
        let mut child = Command::new(&exe)
            .args([
                "bird",
                "--id",
                &format!("bird-{n:02}"),
                "--home",
                home,
                "--demo",
                "--protocol",
                config.target.protocol.as_str(),
                "--wait",
                &wait,
                "--supervised",
            ])
            .args(
                config
                    .report
                    .formats
                    .iter()
                    .flat_map(|f| ["--format", f.name()]),
            )
            .arg("--report")
            .arg(report_dir.join("birds").join(format!("bird-{n:02}")))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("starting a demo bird")?;
        let pipe = child.stdin.take().expect("piped bird stdin");
        let stop = stop.clone();
        children.push(scheduler.spawn(move |_| async move {
            let outcome = {
                let wait = child.status();
                let stopped = stop.cancelled();
                futures_util::pin_mut!(wait, stopped);
                match select(wait, stopped).await {
                    Either::Left((res, _)) => Some(res),
                    Either::Right(((), _)) => None,
                }
            };
            match outcome {
                Some(res) => res,
                None => {
                    drop(pipe);
                    match rt::timeout(Duration::from_secs(10), child.status()).await {
                        Ok(res) => res,
                        Err(_) => {
                            let _ = child.kill();
                            child.status().await
                        }
                    }
                }
            }
        }));
    }
    Ok(children)
}

pub async fn supervise(mut children: DemoChildren, stop: CancelToken, telemetry: Arc<Telemetry>) {
    loop {
        if children.is_empty() {
            stop.cancelled().await;
            return;
        }
        let next = {
            let cancelled = stop.cancelled();
            let done = children.next();
            futures_util::pin_mut!(cancelled, done);
            match select(cancelled, done).await {
                Either::Left(((), _)) => None,
                Either::Right((item, _)) => Some(item),
            }
        };
        match next {
            None => {
                while let Some(res) = children.next().await {
                    if !matches!(res, Ok(Ok(s)) if s.success()) {
                        telemetry.event(Level::Error, "demo_bird_shutdown_failed");
                    }
                }
                return;
            }
            Some(Some(_)) => {
                telemetry.event(Level::Warn, "demo_bird_unexpected_exit");
            }
            Some(None) => (),
        }
    }
}
