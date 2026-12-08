mod acceptance;
mod assertions;
mod auth;
mod bird;
mod check_fleet;
mod compare;
mod config;
mod conformance;
mod dashboard;
mod fixture;
mod flock;
mod mcp;
mod metrics;
mod net;
mod report;
mod rt;
mod runner;
mod telemetry;
#[cfg(test)]
mod tests;
mod upstream_conformance;

use std::{future::Future, io::Write as _, net::SocketAddr, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use arty::task::Scheduler;
use async_net::TcpListener;
use clap::{Args, Parser, Subcommand};
use futures_util::future::{Either, select};

use config::{Config, DEFAULT_PATH, StartOptions, loopback_addr};
use rt::CancelToken;
use runner::{Run, Status};
use telemetry::{Level, Logging, Telemetry};

#[derive(Parser)]
#[command(
    name = "starling",
    version,
    about,
    after_help = "Try it: starling demo --duration 5s\nCreate a workload: starling init"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run a bounded MCP conformance profile once; never invokes tools.
    Check(conformance::Check),
    /// Collect conformance results from an expected set of independent workers.
    Collect(check_fleet::Collect),
    /// Compare two saved report bundles and gate regressions; sends no requests.
    Compare(compare::CompareArgs),
    /// Create a starter workload in a new YAML or TOML file.
    Init {
        #[arg(value_name = "FILE", default_value = DEFAULT_PATH)]
        file: PathBuf,
    },
    /// Try Starling with its own local fixture; no config or second terminal needed.
    Demo {
        /// Launch 1-8 independent self-check birds, each with its own local fixture.
        #[arg(long, requires = "web", value_parser = clap::value_parser!(u8).range(1..=8))]
        birds: Option<u8>,
        #[command(flatten)]
        options: StartOptions,
        #[command(flatten)]
        output: RunOutput,
    },
    /// Phone home with one process's live telemetry. The controller cannot assign work.
    Bird(bird::Bird),
    /// Serve a local MCP fixture with echo, status and reject tools and an ask prompt.
    Fixture {
        #[arg(long, default_value = "127.0.0.1:8081", value_parser = loopback_addr)]
        listen: SocketAddr,
    },
    /// Check the workload and local limits, without sending requests.
    Validate {
        /// TOML or YAML workload file.
        #[arg(long, default_value = DEFAULT_PATH)]
        config: PathBuf,
        #[command(flatten)]
        options: StartOptions,
        #[command(flatten)]
        auth: auth::AuthOptions,
    },
    /// Run a workload and persist a new report bundle.
    Run {
        /// Require an assert section, --baseline with baseline rules, or --upstream-conformance results before starting the workload.
        #[arg(long = "assert")]
        require_assert: bool,
        /// Compare against a saved summary.json or report directory; checked before the run starts.
        #[arg(long, value_name = "PATH")]
        baseline: Option<PathBuf>,
        /// Attach modelcontextprotocol/conformance results (checks.json or its output directory); checked before the run starts.
        #[arg(long, value_name = "PATH")]
        upstream_conformance: Option<PathBuf>,
        /// Workload file (alternative to --config).
        #[arg(value_name = "FILE", conflicts_with = "config")]
        workload: Option<PathBuf>,
        /// TOML or YAML workload file.
        #[arg(long, default_value = DEFAULT_PATH)]
        config: PathBuf,
        #[command(flatten)]
        options: StartOptions,
        #[command(flatten)]
        auth: auth::AuthOptions,
        #[command(flatten)]
        output: RunOutput,
    },
}

#[derive(Args)]
struct RunOutput {
    /// Start the workload from the local browser dashboard.
    #[arg(long, conflicts_with = "headless")]
    web: bool,
    /// Start immediately without the dashboard (default).
    #[arg(long)]
    headless: bool,
    /// Emit one native report document on stdout instead of the human summary.
    #[arg(long, value_name = "FORMAT", value_enum, conflicts_with = "web")]
    stdout: Option<report::Format>,
    /// Dashboard address. Port 0 selects a free port.
    #[arg(long, value_parser = loopback_addr, requires = "web")]
    listen: Option<SocketAddr>,
    /// Separate Protobuf-over-HTTP/1.1 telemetry listener (default: a free loopback port). Non-loopback requires mTLS.
    #[arg(long, requires = "web", value_name = "IP:PORT")]
    bird_listen: Option<SocketAddr>,
    /// New report directory; defaults to a unique path under out/.
    #[arg(long)]
    report: Option<PathBuf>,
}

fn main() -> Result<()> {
    let command = Cli::parse().command;
    match command {
        Command::Init { file } => {
            config::write_starter(&file)?;
            println!(
                "Created {}. Set the target and tools, or use `starling fixture` to try the defaults.",
                file.display()
            );
            Ok(())
        }
        Command::Validate {
            config,
            options,
            auth,
        } => {
            let cfg = Config::read_with_auth(&config, options, &auth)?;
            println!(
                "Valid: {} users, {} workload threads, {} {} requests; duration {}, wait {}, timeout {}; endpoint {} ({}); requested MCP {}",
                cfg.load.users,
                cfg.load.threads,
                cfg.tasks.len(),
                cfg.run.mode.label(),
                humantime::format_duration(cfg.run.duration),
                humantime::format_duration(cfg.load.wait),
                humantime::format_duration(cfg.load.timeout),
                cfg.target.selected.as_deref().unwrap_or("default"),
                cfg.target.endpoint().origin().ascii_serialization(),
                cfg.target.protocol.as_str(),
            );
            if let Some(target_auth) = cfg.target.auth {
                println!(
                    "Target auth: bearer env {} bound to {}",
                    target_auth.bearer_env, target_auth.origin
                );
            }
            if let Some(criteria) = cfg.acceptance {
                println!(
                    "Performance assertions: {}",
                    serde_json::to_string(&criteria)?
                );
            }
            if let Some(criteria) = cfg.regression {
                println!(
                    "Baseline regression rules (apply with --baseline): {}",
                    serde_json::to_string(&criteria)?
                );
            }
            println!(
                "Report formats: {}",
                cfg.report
                    .formats
                    .iter()
                    .map(|f| f.name())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            Ok(())
        }
        Command::Compare(args) => args.run(),
        command => {
            // MCP, flock and optional OTLP clients must agree on the process-wide TLS provider.
            rustls::crypto::ring::default_provider()
                .install_default()
                .map_err(|_| anyhow::anyhow!("could not select the Starling TLS provider"))?;
            let workers = match &command {
                Command::Demo { output, .. } | Command::Run { output, .. } if output.web => 2,
                _ => 1,
            };
            let runtime = rt::build_runtime("starling", workers)
                .map_err(|e| anyhow::anyhow!("could not start application runtime: {e}"))?;
            let outcome = runtime
                .scheduler()
                .block_on(
                    move |cx| async move { async_main(cx.scheduler().clone(), command).await },
                )
                .map_err(|e| anyhow::anyhow!("application runtime failed: {e}"));
            let stopped = runtime
                .stop()
                .map_err(|e| anyhow::anyhow!("application runtime shutdown failed: {e}"));
            match (outcome, stopped) {
                (Ok(result), Ok(())) => result,
                (Ok(Err(err)), Err(stop_err)) => Err(err.context(stop_err.to_string())),
                (Ok(Ok(())), Err(stop_err)) => Err(stop_err),
                (Err(rt_err), _) => Err(rt_err),
            }
        }
    }
}

async fn async_main(scheduler: Scheduler, command: Command) -> Result<()> {
    let (role, bird) = match &command {
        Command::Check(args) => ("check", args.id.as_deref()),
        Command::Collect(_) => ("collector", None),
        Command::Bird(args) => ("bird", Some(args.id.as_str())),
        Command::Demo { output, .. } | Command::Run { output, .. } => {
            (if output.web { "controller" } else { "runner" }, None)
        }
        Command::Fixture { .. } => ("fixture", None),
        Command::Init { .. } | Command::Validate { .. } | Command::Compare(_) => ("cli", None),
    };
    let logging = Logging::open(&scheduler, role, bird, role != "cli").await?;
    logging.events.event(Level::Info, "process_started");
    let result = execute(scheduler.clone(), command, logging.events.clone()).await;
    if result.is_err() {
        logging.events.event(Level::Error, "process_failed");
    } else {
        logging.events.event(Level::Info, "process_finished");
    }
    match (result, logging.shutdown(&scheduler).await) {
        (Err(command), Err(flush)) => Err(command.context(format!("telemetry: {flush}"))),
        (result, flushed) => result.and(flushed),
    }
}

async fn execute(scheduler: Scheduler, command: Command, telemetry: Arc<Telemetry>) -> Result<()> {
    match command {
        Command::Check(args) => args.run(scheduler).await?,
        Command::Collect(args) => args.run(scheduler, shutdown_signal()?).await?,
        Command::Init { .. } | Command::Validate { .. } | Command::Compare(_) => {
            unreachable!("offline commands return before starting the runtime")
        }
        Command::Bird(args) => args.run(scheduler, shutdown_signal()?, telemetry).await?,
        Command::Demo {
            options,
            output,
            birds,
        } => {
            let listener = TcpListener::bind(("127.0.0.1", 0))
                .await
                .context("binding demo fixture")?;
            let address = listener.local_addr()?;
            let cfg = Config::demo(address, options)?;
            let signal = shutdown_signal()?;
            if output.stdout.is_none() {
                println!("Demo fixture: http://{address}/mcp");
            }
            fixture::alongside(
                scheduler.clone(),
                listener,
                run_workload(
                    scheduler,
                    Run::new(cfg, telemetry),
                    output,
                    Some(address),
                    birds.unwrap_or(0),
                    signal,
                ),
            )
            .await?;
        }
        Command::Fixture { listen } => {
            let listener = TcpListener::bind(listen).await.context("binding fixture")?;
            let signal = shutdown_signal()?;
            println!("Fixture: http://{}/mcp", listener.local_addr()?);
            let _ = std::io::stdout().flush();
            let done = CancelToken::new();
            let server = fixture::serve(scheduler, listener, done.clone());
            futures_util::pin_mut!(server, signal);
            match select(server, signal).await {
                Either::Left((result, _)) => result?,
                Either::Right((event, server)) => {
                    event?;
                    done.cancel();
                    server.await?;
                }
            }
        }
        Command::Run {
            config,
            require_assert,
            baseline,
            upstream_conformance,
            workload,
            options,
            auth,
            output,
        } => {
            let mut cfg = Config::read_with_auth(&workload.unwrap_or(config), options, &auth)?;
            if let Some(path) = &baseline {
                cfg.baseline = Some(Arc::new(compare::load_baseline(path)?));
            }
            if let Some(path) = &upstream_conformance {
                cfg.upstream_conformance = Some(Arc::new(upstream_conformance::load(path)?));
                cfg.upstream_gate = require_assert;
            }
            let regression_gate = cfg.baseline.is_some() && cfg.regression.is_some();
            if require_assert
                && cfg.acceptance.is_none()
                && !regression_gate
                && cfg.upstream_conformance.is_none()
            {
                bail!(
                    "--assert requires an assert section in the workload config, or --baseline with a baseline section, or --upstream-conformance results"
                );
            }
            cfg.resolve_auth()?;
            run_workload(
                scheduler,
                Run::new(cfg, telemetry),
                output,
                None,
                0,
                shutdown_signal()?,
            )
            .await?;
        }
    }
    Ok(())
}

fn shutdown_signal() -> Result<impl Future<Output = Result<()>>> {
    // Install Unix handlers before advertising readiness, including when running as PID 1.
    #[cfg(unix)]
    {
        use async_signal::{Signal, Signals};
        use futures_util::StreamExt;
        let mut signals =
            Signals::new([Signal::Int, Signal::Term]).context("listening for SIGINT/SIGTERM")?;
        Ok(async move {
            signals
                .next()
                .await
                .context("signal listener closed")?
                .context("receiving termination signal")?;
            Ok(())
        })
    }
    #[cfg(not(unix))]
    {
        let (tx, rx) = async_channel::bounded::<()>(1);
        ctrlc::set_handler(move || {
            let _ = tx.try_send(());
        })
        .context("listening for Ctrl+C")?;
        Ok(async move {
            rx.recv().await.context("Ctrl+C listener closed")?;
            Ok(())
        })
    }
}

async fn run_workload(
    scheduler: Scheduler,
    run: Arc<Run>,
    output: RunOutput,
    demo_fixture: Option<SocketAddr>,
    birds: u8,
    signal: impl Future<Output = Result<()>>,
) -> Result<()> {
    let listener = if output.web {
        let dashboard_port = if demo_fixture.is_some() { 0 } else { 8787 };
        Some(
            TcpListener::bind(
                output
                    .listen
                    .unwrap_or(([127, 0, 0, 1], dashboard_port).into()),
            )
            .await
            .context("binding dashboard")?,
        )
    } else {
        None
    };
    let dir = report::reserve(output.report)?;
    let (dir, frame) = if let Some(listener) = listener {
        dashboard::serve(
            scheduler,
            listener,
            run,
            dashboard::ServeConfig {
                dir,
                demo_fixture,
                bird_listen: output.bird_listen.unwrap_or(([127, 0, 0, 1], 0).into()),
                birds,
            },
            signal,
        )
        .await?
    } else {
        run.start(Default::default())?;
        let execute = run.clone().execute(dir.clone());
        futures_util::pin_mut!(execute, signal);
        let frame = match select(execute, signal).await {
            Either::Left((result, _)) => result?,
            Either::Right((event, execute)) => {
                event?;
                run.stop();
                execute.await?
            }
        };
        (dir, frame)
    };
    if let Some(format) = output.stdout {
        let data = format.primary().render(&frame)?;
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(&data)
            .context("writing report to stdout")?;
        stdout.flush().context("flushing report to stdout")?;
        return run_verdict(&frame);
    }
    finish(&dir, &frame)
}

fn finish(dir: &std::path::Path, frame: &runner::Frame) -> Result<()> {
    println!(
        "{} calls, {} failed. Report: {}",
        frame.view.calls.count,
        frame.view.calls.failed,
        report::primary_path(dir, frame).display()
    );
    if let Some(gate) = &frame.view.acceptance {
        println!("Performance gate: {}", gate.status.label());
        for check in &gate.checks {
            println!("  {check} ({})", check.verdict());
        }
    }
    if let Some(comparison) = &frame.view.comparison {
        print!("{comparison}");
    }
    if let Some(upstream) = &frame.view.upstream_conformance {
        print!("{upstream}");
    }
    if !frame.view.assertions.is_empty() {
        let passed = frame
            .view
            .assertions
            .iter()
            .filter(|c| c.status == runner::CaseStatus::Passed)
            .count();
        println!(
            "Case assertions: {passed}/{} passed",
            frame.view.assertions.len()
        );
    }
    run_verdict(frame)
}

fn run_verdict(frame: &runner::Frame) -> Result<()> {
    if frame.view.status == Status::Failed {
        bail!("{}", frame.view.reason.as_deref().unwrap_or("run failed"));
    }
    Ok(())
}
