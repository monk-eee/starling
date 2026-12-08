use std::{future::Future, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Result, bail};
use arty::task::Scheduler;
use async_lock::Semaphore;
use async_net::TcpListener;
use async_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use bytes::Bytes;
use futures_util::{
    FutureExt, StreamExt,
    future::{Either, select, try_join3},
};
use http::{HeaderValue, Method, StatusCode, header};
use serde::{Deserialize, Serialize};

use crate::{
    bird,
    config::{Config, MAX_CONFIG_BYTES, Protocol, STARTER_YAML, StartOptions},
    conformance::{self, Selection},
    flock,
    metrics::Point,
    net::http_server::{self, HttpReq, HttpResp, ServerOptions, WsSocket},
    report,
    rt::{self, CancelToken, WatchReceiver, WatchSender, watch_channel},
    runner::{Frame, Overview, Run},
    telemetry::Level,
};

#[derive(Clone)]
struct Slot {
    generation: u64,
    run: Arc<Run>,
    dir: PathBuf,
}

type Controller = WatchSender<Slot>;

#[derive(Clone)]
struct DashboardState {
    address: SocketAddr,
    controller: Controller,
    gate: Arc<Semaphore>,
    demo_fixture: Option<SocketAddr>,
    flock_feed: flock::Feed,
}

pub struct ServeConfig {
    pub dir: PathBuf,
    pub demo_fixture: Option<SocketAddr>,
    pub bird_listen: SocketAddr,
    pub birds: u8,
}

pub async fn serve(
    scheduler: Scheduler,
    listener: TcpListener,
    run: Arc<Run>,
    config: ServeConfig,
    signal: impl Future<Output = Result<()>>,
) -> Result<(PathBuf, Arc<Frame>)> {
    let ServeConfig {
        dir,
        demo_fixture,
        bird_listen,
        birds,
    } = config;
    let address = listener.local_addr()?;
    let hub = flock::Hub::bind(bird_listen).await?;
    let shutdown = CancelToken::new();
    let rpc_stop = CancelToken::new();
    let children = bird::spawn_demos(
        &scheduler,
        birds,
        &hub.endpoint,
        bird_listen,
        &dir,
        run.config(),
        shutdown.clone(),
    )?;
    println!("Dashboard: http://{address}");
    println!("Bird telemetry: {}", hub.endpoint);
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let telemetry = run.telemetry.clone();
    let (controller, mut runs) = watch_channel(Slot {
        generation: 1,
        run,
        dir,
    });
    let state = DashboardState {
        address,
        controller,
        gate: Arc::new(Semaphore::new(1)),
        demo_fixture,
        flock_feed: flock::Feed::new(
            hub.flock.clone(),
            shutdown.clone(),
            hub.endpoint.clone(),
            birds,
        ),
    };
    let options = ServerOptions {
        tls: None,
        max_body_for: Arc::new(|method, path| {
            if *method == Method::POST && path == "/api/v1/runs/local/workload" {
                MAX_CONFIG_BYTES
            } else {
                2048
            }
        }),
        request_timeout: None,
    };
    let server = http_server::serve(
        scheduler.clone(),
        listener,
        options,
        shutdown.clone(),
        move |req| {
            let state = state.clone();
            async move { route_request(state, req).await }
        },
    );
    futures_util::pin_mut!(server);
    let lifecycle = async {
        let signal = signal.fuse();
        futures_util::pin_mut!(signal);
        loop {
            let slot = runs.borrow_and_update().clone();
            let execute = slot.run.clone().execute(slot.dir.clone()).fuse();
            futures_util::pin_mut!(execute);
            let frame = {
                let changed = runs.changed().fuse();
                futures_util::pin_mut!(changed);
                futures_util::select! {
                    result = execute => result?,
                    changed = changed => { changed?; continue; }
                    event = signal => {
                        event?;
                        slot.run.stop();
                        return Ok((slot.dir, execute.await?));
                    }
                }
            };
            println!(
                "Report: {}. Dashboard remains open; Ctrl+C to exit.",
                report::primary_path(&slot.dir, &frame).display()
            );
            let changed = runs.changed().fuse();
            futures_util::pin_mut!(changed);
            futures_util::select_biased! {
                changed = changed => changed?,
                event = signal => { event?; return Ok((slot.dir, frame)); }
            }
        }
    };
    let web = async {
        let _stop = shutdown.clone().drop_guard();
        futures_util::pin_mut!(lifecycle);
        match select(server.as_mut(), lifecycle).await {
            Either::Left((result, _)) => {
                result?;
                bail!("dashboard stopped unexpectedly");
            }
            Either::Right((result, _)) => {
                shutdown.cancel();
                server.await?;
                result
            }
        }
    };
    let supervise = async {
        bird::supervise(children, shutdown.clone(), telemetry).await;
        rpc_stop.cancel();
        Ok(())
    };
    let (result, (), ()) =
        try_join3(web, hub.serve(scheduler, rpc_stop.clone()), supervise).await?;
    Ok(result)
}

async fn route_request(state: DashboardState, req: HttpReq) -> HttpResp {
    let host = req
        .headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let addr = state.address;
    let host_ok = host == addr.to_string()
        || host == format!("localhost:{}", addr.port())
        || (addr.port() == 80
            && (host == "localhost" || host == addr.to_string().trim_end_matches(":80")));
    let foreign_origin = req
        .headers
        .get(header::ORIGIN)
        .is_some_and(|v| v.as_bytes() != format!("http://{host}").as_bytes());
    if !host_ok
        || foreign_origin
        || (req.method == Method::POST
            && req
                .headers
                .get("x-starling-control")
                .is_none_or(|v| v != "1"))
    {
        return HttpResp::empty(StatusCode::FORBIDDEN);
    }

    let path = req.uri.path().to_owned();
    let resp = match (req.method.clone(), path.as_str()) {
        (Method::GET, "/") => HttpResp::html(report::DASHBOARD),
        (Method::GET, "/api/v1/health") => {
            HttpResp::json(StatusCode::OK, &serde_json::json!({"status": "ok"}))
        }
        (Method::GET, "/api/v1/runs/local") => {
            HttpResp::json(StatusCode::OK, &*state.controller.borrow().run.snapshot())
        }
        (Method::POST, "/api/v1/runs/local/start") => {
            start(&state.controller, &state.gate, req.body)
        }
        (Method::POST, "/api/v1/runs/local/check") => {
            check(&state.controller, &state.gate, req.body).await
        }
        (Method::POST, "/api/v1/runs/local/stop") => {
            if state.controller.borrow().run.stop() {
                HttpResp::empty(StatusCode::ACCEPTED)
            } else {
                HttpResp::empty(StatusCode::CONFLICT)
            }
        }
        (Method::POST, "/api/v1/runs/local/next") => prepare_run(&state.controller, None),
        (Method::POST, "/api/v1/runs/local/workload") => match std::str::from_utf8(&req.body) {
            Ok(body) => match Config::from_browser_yaml(body) {
                Ok(cfg) => prepare_run(&state.controller, Some(cfg)),
                Err(e) => HttpResp::text(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
            },
            Err(_) => HttpResp::text(StatusCode::BAD_REQUEST, "Workload must be UTF-8."),
        },
        (Method::GET, "/api/v1/workload/example") => {
            // Only a fixture address generated by the demo can appear in the public template.
            let yaml = match state.demo_fixture {
                Some(addr) => STARTER_YAML.replacen(
                    "http://127.0.0.1:8081/mcp",
                    &format!("http://{addr}/mcp"),
                    1,
                ),
                None => STARTER_YAML.to_owned(),
            };
            HttpResp::bytes(StatusCode::OK, "application/yaml", yaml).with_header(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"starling.yaml\""),
            )
        }
        (Method::GET, "/api/v1/runs/local/live") => upgrade(&state.controller, &req),
        (Method::GET, "/api/v1/runs/local/export") => export(&state.controller, req.uri.query()),
        (Method::GET, "/api/v1/flock") => state.flock_feed.handle_snapshot(),
        (Method::GET, "/api/v1/flock/live") => state.flock_feed.handle_upgrade(&req),
        _ => HttpResp::empty(StatusCode::NOT_FOUND),
    };

    if resp.status == StatusCode::SWITCHING_PROTOCOLS {
        return resp;
    }
    resp.with_header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
        .with_header(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"))
}

fn start(controller: &Controller, gate: &Arc<Semaphore>, body: Bytes) -> HttpResp {
    let Some(_permit) = gate.try_acquire() else {
        return HttpResp::empty(StatusCode::CONFLICT);
    };
    let options = if body.is_empty() {
        StartOptions::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => {
                return HttpResp::text(
                    StatusCode::BAD_REQUEST,
                    "Expected a JSON object with valid run settings and a supported MCP protocol.",
                );
            }
        }
    };
    match controller.borrow().run.start(options) {
        Ok(true) => HttpResp::empty(StatusCode::ACCEPTED),
        Ok(false) => HttpResp::empty(StatusCode::CONFLICT),
        Err(e) => HttpResp::text(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckOptions {
    protocol: Option<Protocol>,
    endpoint: Option<String>,
    #[serde(default)]
    all_protocols: bool,
}

async fn check(controller: &Controller, gate: &Arc<Semaphore>, body: Bytes) -> HttpResp {
    let Some(_permit) = gate.try_acquire() else {
        return HttpResp::text(StatusCode::CONFLICT, "Another check is in progress.");
    };
    let Ok(options) = serde_json::from_slice::<CheckOptions>(&body) else {
        return HttpResp::text(StatusCode::BAD_REQUEST, "Invalid conformance selection.");
    };
    let run = controller.borrow().run.clone();
    if run.snapshot().view.status != crate::runner::Status::Ready {
        return HttpResp::text(StatusCode::CONFLICT, "Checks require a ready run.");
    }
    let cfg = match run.config().clone().with_options(StartOptions {
        endpoint: options.endpoint,
        ..Default::default()
    }) {
        Ok(cfg) => cfg,
        Err(e) => return HttpResp::text(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
    };
    let selection = Selection {
        protocol: options.protocol.into_iter().collect(),
        all_protocols: options.all_protocols,
    };
    match selection.for_config(&cfg) {
        Ok(revisions) => {
            let report = conformance::inspect(&cfg, &revisions, "local").await;
            HttpResp::json(StatusCode::OK, &report)
        }
        Err(e) => HttpResp::text(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
    }
}

fn prepare_run(controller: &Controller, workload: Option<Config>) -> HttpResp {
    let mut response = HttpResp::empty(StatusCode::CONFLICT);
    controller.send_if_modified(|slot| {
        let state = slot.run.snapshot().view.status;
        if !state.terminal() && !(state == crate::runner::Status::Ready && workload.is_some()) {
            return false;
        }
        let dir = if state.terminal() {
            report::reserve_in(slot.dir.parent().unwrap_or(&slot.dir))
        } else {
            Ok(slot.dir.clone())
        };
        match dir {
            Ok(dir) => {
                // CLI-supplied baseline and upstream results outlive browser-loaded workloads.
                let workload = workload.map(|mut cfg| {
                    let previous = slot.run.config();
                    cfg.baseline = previous.baseline.clone();
                    cfg.upstream_conformance = previous.upstream_conformance.clone();
                    cfg.upstream_gate = previous.upstream_gate;
                    cfg
                });
                *slot = Slot {
                    generation: slot.generation + 1,
                    run: Run::new(
                        workload.unwrap_or_else(|| slot.run.config().clone()),
                        slot.run.telemetry.clone(),
                    ),
                    dir,
                };
                response = HttpResp::json(
                    StatusCode::ACCEPTED,
                    &serde_json::json!({ "generation": slot.generation }),
                );
                true
            }
            Err(_) => {
                slot.run
                    .telemetry
                    .event(Level::Error, "report_reservation_failed");
                response = HttpResp::empty(StatusCode::INTERNAL_SERVER_ERROR);
                false
            }
        }
    });
    response
}

fn parse_export_file(query: Option<&str>) -> Result<Option<String>, ()> {
    let Some(query) = query.filter(|q| !q.is_empty()) else {
        return Ok(None);
    };
    let mut file = None;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        if k == "file" && file.is_none() {
            file = Some(v.into_owned());
        } else {
            return Err(());
        }
    }
    Ok(file)
}

fn export(controller: &Controller, query: Option<&str>) -> HttpResp {
    let Ok(requested_file) = parse_export_file(query) else {
        return HttpResp::text(StatusCode::BAD_REQUEST, "Unknown report file.");
    };
    let run = controller.borrow().run.clone();
    let frame = run.snapshot();
    if !frame.view.status.terminal() {
        return HttpResp::empty(StatusCode::CONFLICT);
    }
    let Some(file) = report::Artifact::named(requested_file.as_deref().unwrap_or("index.html"))
    else {
        return HttpResp::text(StatusCode::BAD_REQUEST, "Unknown report file.");
    };
    match file.render(&frame) {
        Ok(bytes) => {
            let name = if matches!(file, report::Artifact::Dashboard) {
                "starling-report.html"
            } else {
                file.name()
            };
            let resp = HttpResp::bytes(StatusCode::OK, file.content_type(), bytes);
            match HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
                Ok(disposition) => resp.with_header(header::CONTENT_DISPOSITION, disposition),
                Err(_) => resp,
            }
        }
        Err(_) => {
            run.telemetry.event(Level::Error, "report_export_failed");
            HttpResp::text(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not export the run report.",
            )
        }
    }
}

fn upgrade(controller: &Controller, req: &HttpReq) -> HttpResp {
    let runs = controller.subscribe();
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(1024);
    config.max_frame_size = Some(1024);
    HttpResp::websocket(req, config, move |socket| live(socket, runs))
}

#[derive(Serialize)]
struct MessageBody<'a> {
    generation: u64,
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(flatten)]
    overview: &'a Overview,
    series: &'a [Point],
}

async fn live(mut socket: WsSocket, mut runs: WatchReceiver<Slot>) {
    let subscribe = |slot: &Slot| (slot.generation, slot.run.subscribe());
    let (mut generation, mut feed) = subscribe(&runs.borrow_and_update());
    let mut previous = None;
    loop {
        let frame = feed.borrow_and_update().clone();
        let sequence = frame.view.sequence;
        // A slow reader skips publications rather than slowing down the runner.
        let (kind, from) = match previous {
            Some((seq, len)) if seq + 1 == sequence => ("tick", len),
            _ => ("snapshot", 0),
        };
        let body = MessageBody {
            generation,
            kind,
            overview: &frame.view,
            series: &frame.series[from..],
        };
        let Ok(text) = serde_json::to_string(&body) else {
            return;
        };
        if !matches!(
            rt::timeout(
                Duration::from_secs(5),
                socket.send(Message::Text(text.into()))
            )
            .await,
            Ok(Ok(()))
        ) {
            return;
        }
        previous = Some((sequence, frame.series.len()));
        loop {
            enum Next {
                RunChanged(Result<(), rt::WatchClosed>),
                FeedChanged(Result<(), rt::WatchClosed>),
                Incoming(Option<Result<Message, async_tungstenite::tungstenite::Error>>),
            }
            let event = {
                let run_changed = runs.changed().fuse();
                let feed_changed = feed.changed().fuse();
                let incoming = socket.next().fuse();
                futures_util::pin_mut!(run_changed, feed_changed, incoming);
                futures_util::select_biased! {
                    c = run_changed => Next::RunChanged(c),
                    c = feed_changed => Next::FeedChanged(c),
                    m = incoming => Next::Incoming(m),
                }
            };
            match event {
                Next::RunChanged(Ok(())) => {
                    (generation, feed) = subscribe(&runs.borrow_and_update());
                    previous = None;
                    break;
                }
                Next::RunChanged(Err(_)) | Next::FeedChanged(Err(_)) => return,
                Next::FeedChanged(Ok(())) => break,
                Next::Incoming(Some(Ok(Message::Text(s)))) if s == "snapshot" => {
                    previous = None;
                    break;
                }
                Next::Incoming(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => (),
                Next::Incoming(_) => return,
            }
        }
    }
}
