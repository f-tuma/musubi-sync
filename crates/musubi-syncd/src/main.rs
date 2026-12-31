//! `musubi-syncd`: the server binary.
//!
//! ```text
//! musubi-syncd serve   [--config <file>]
//! musubi-syncd health  [--config <file>]                (node running)
//! musubi-syncd backup  [--config <file>] --to <dir>     (node running)
//! musubi-syncd restore [--config <file>] --from <dir> [--discard-log]   (node stopped)
//! musubi-syncd accept-outbox-loss [--config <file>] --tenant <id>       (node stopped)
//! ```
//!
//! Without `--config` the settings come from the environment (`env.rs`).
//! `MUSUBI_LOG` sets the log level (`error` … `trace`, default `info`).
//! `SENTRY_DSN` turns on error reporting (config section `sentry`).

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use musubi_syncd::config::Config;
use musubi_syncd::{App, env};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

const USAGE: &str = "usage: musubi-syncd serve [--config <file>]
       musubi-syncd health [--config <file>]
       musubi-syncd backup [--config <file>] --to <dir>
       musubi-syncd restore [--config <file>] --from <dir> [--discard-log]
       musubi-syncd accept-outbox-loss [--config <file>] --tenant <id>
without --config the settings come from the environment";

/// How long a stop signal waits for open requests and running work.
const GRACE: Duration = Duration::from_secs(5);

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("musubi-syncd: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().ok_or(USAGE)?;
    let (mut config, mut dir, mut tenant, mut discard_log) = (None, None, None, false);
    while let Some(flag) = args.next() {
        if (cmd.as_str(), flag.as_str()) == ("restore", "--discard-log") {
            discard_log = true;
            continue;
        }
        let v = args.next().ok_or(USAGE)?;
        match (cmd.as_str(), flag.as_str()) {
            (_, "--config") => config = Some(PathBuf::from(v)),
            ("backup", "--to") | ("restore", "--from") => dir = Some(PathBuf::from(v)),
            ("accept-outbox-loss", "--tenant") => {
                tenant = Some(v.parse().map_err(|e| format!("--tenant {v}: {e}"))?);
            }
            _ => return Err(USAGE.into()),
        }
    }
    let rt = || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())
    };
    // First of all: reading the settings, or a migration, can take long.
    let node = match cmd.as_str() {
        "serve" => {
            let rt = rt()?;
            let stop = Stop::listen(&rt)?;
            Some((rt, stop))
        }
        _ => None,
    };
    let path = config;
    let config = match &path {
        Some(p) => Config::load(p)?,
        None => env::load()?,
    };
    // Runs every few seconds next to the node: no log of its own, no reports.
    if (cmd.as_str(), &dir, &tenant) == ("health", &None, &None) {
        return rt()?.block_on(musubi_syncd::health::check(&config));
    }
    // Lives until `run` returns, so queued events are flushed then.
    let sentry = musubi_syncd::report::init(&config.sentry)?;
    let level = std::env::var("MUSUBI_LOG")
        .ok()
        .and_then(|l| l.parse::<LevelFilter>().ok())
        .unwrap_or(LevelFilter::INFO);
    tracing_subscriber::registry()
        .with(level)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(sentry.is_some().then(musubi_syncd::report::layer))
        .init();
    match &path {
        None => env::warn_if_shared(),
        Some(p) => {
            Config::warn_if_shared(p);
            for name in env::unused() {
                tracing::warn!("{name} is set but not read: with --config only the file counts");
            }
        }
    }
    if let Some((rt, stop)) = node {
        let r = rt.block_on(serve(config, stop));
        // Work still running (a blocking store call) does not hold the exit.
        rt.shutdown_timeout(GRACE);
        return r;
    }
    match (cmd.as_str(), dir, tenant) {
        ("backup", Some(to), None) => rt()?.block_on(musubi_syncd::backup(&config, &to)),
        ("restore", Some(from), None) => musubi_syncd::restore(&config, &from, discard_log),
        ("accept-outbox-loss", None, Some(t)) => musubi_syncd::accept_outbox_loss(&config, t),
        _ => Err(USAGE.into()),
    }
}

async fn serve(c: Config, stop: Stop) -> Result<(), String> {
    let app = App::open(&c)?;
    app.lock_until_exit();
    app.engine().catch_up().await.map_err(|e| e.to_string())?;
    let tenants = app.tenants()?;
    let queued = app.engine().queue_maintain(tenants.clone()).await;
    queued.map_err(|e| e.to_string())?;
    let resumed = app.engine().resume_removals(tenants.clone()).await;
    resumed.map_err(|e| e.to_string())?;
    // The scheduler runs until this handle drops at shutdown.
    let engine = app.engine().start();
    // Stored items decoded by an older codec or schema; runs once, in the background.
    let _redecode = app.engine().start_redecode(tenants.clone());
    // Deliveries of accepted mutations; each tenant's replay resumes its own.
    let delivery = app.engine().start_delivery();
    app.serving(&engine, &delivery);
    let replay = app.clone();
    tokio::spawn(async move {
        for t in tenants {
            if let Err(e) = replay.engine().replay(t).await {
                tracing::error!(tenant = %t, error = %e, "replaying accepted mutations");
            }
        }
    });
    let listener = tokio::net::TcpListener::bind(c.listen)
        .await
        .map_err(|e| format!("{}: {e}", c.listen))?;
    // The bench takes the zeros of the WAL out of W1–W3 (docs/plan/phase1.md 6.5).
    // The accept log may lie on another file system.
    for (what, dir) in [
        ("WAL of main.db", &c.data_dir),
        ("accept log", &c.accept_log_dir()),
    ] {
        let ahead = musubi_store_sqlite::gains_from_ahead(dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        eprintln!(
            "musubi-syncd: {what} written ahead: {ahead} ({})",
            dir.display()
        );
    }
    let stop = stop.serving();
    eprintln!("musubi-syncd: listening on {}", c.listen);
    let (stopping, mut stopped) = tokio::sync::watch::channel(false);
    let server = axum::serve(listener, app.router()).with_graceful_shutdown(async move {
        stop.await;
        eprintln!("musubi-syncd: stopping");
        let _ = stopping.send(true);
    });
    // Open streams (`/v1/stream`) never end by themselves: after the grace
    // period they are cut.
    let cut = async {
        let _ = stopped.wait_for(|s| *s).await;
        tokio::time::sleep(GRACE).await;
    };
    tokio::select! {
        r = server => r.map_err(|e| e.to_string()),
        () = cut => {
            eprintln!("musubi-syncd: open connections cut after {GRACE:?}");
            Ok(())
        }
    }
}

/// The stop signal of `serve`. As the first process of a container the node
/// gets only the signals it handles, so it handles them from the start: until
/// it serves, a signal ends the process where it is. Nothing is lost by that,
/// because the stores are made for a kill at any moment.
struct Stop {
    phase: Arc<Mutex<Phase>>,
    signalled: tokio::sync::oneshot::Receiver<()>,
}

#[derive(PartialEq)]
enum Phase {
    Starting,
    Serving,
}

impl Stop {
    /// Installs the handlers.
    fn listen(rt: &tokio::runtime::Runtime) -> Result<Self, String> {
        let signal = {
            let _in = rt.enter();
            stop_signal()?
        };
        let phase = Arc::new(Mutex::new(Phase::Starting));
        let (send, signalled) = tokio::sync::oneshot::channel();
        let seen = phase.clone();
        rt.spawn(async move {
            signal.await;
            // Held to the exit, so that a node about to serve does not begin to.
            let phase = seen.lock().unwrap_or_else(|p| p.into_inner());
            if *phase == Phase::Starting {
                eprintln!("musubi-syncd: stopped before it listened");
                std::process::exit(0);
            }
            // The server may have ended by itself.
            let _ = send.send(());
        });
        Ok(Self { phase, signalled })
    }

    /// From now on a signal ends this instead of the process.
    fn serving(self) -> impl Future<Output = ()> {
        *self.phase.lock().unwrap_or_else(|p| p.into_inner()) = Phase::Serving;
        async move {
            // The task sends before it ends, unless the runtime is going down.
            let _ = self.signalled.await;
        }
    }
}

/// SIGINT or SIGTERM.
#[cfg(unix)]
fn stop_signal() -> Result<impl Future<Output = ()> + Send + 'static, String> {
    use tokio::signal::unix::{SignalKind, signal};
    let listen = |k| signal(k).map_err(|e| format!("signal handler: {e}"));
    let mut int = listen(SignalKind::interrupt())?;
    let mut term = listen(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = int.recv() => {}
            _ = term.recv() => {}
        }
    })
}

/// Ctrl-C.
#[cfg(not(unix))]
fn stop_signal() -> Result<impl Future<Output = ()> + Send + 'static, String> {
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}
