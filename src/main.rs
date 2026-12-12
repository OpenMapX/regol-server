use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
    sync::Arc,
};

use clap::{Parser, Subcommand};
use regol_server::{
    builder::{self, SystemEnv},
    config::Config,
    corpus::{self, Entry, Expectations},
    interpreter::{Interpreter, Limits},
    library::{LibraryHandle, Lifecycle, Progress},
    status,
};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the Overpass API (the default).
    Serve,
    /// Build a GOL from a PBF.
    Build {
        pbf: PathBuf,
        out: PathBuf,
        #[arg(long)]
        memory_limit_mib: Option<u64>,
    },
    /// Exit 0 when the local server is ready.
    Healthcheck,
    /// Run every `ql` of a JSON corpus against the fixture GOL.
    Corpus {
        file: PathBuf,
        /// Minimum element counts by entry ID. Without it, every entry only
        /// needs to answer without a 400 or a remark. The image carries
        /// regol-server's own at `/usr/share/regol/corpus-expectations.json`.
        #[arg(long)]
        expectations: Option<PathBuf>,
    },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
    match Cli::parse().command.unwrap_or(Command::Serve) {
        Command::Build {
            pbf,
            out,
            memory_limit_mib,
        } => build(pbf, out, memory_limit_mib),
        Command::Serve => serve(Config::from_env()?),
        Command::Healthcheck => match status::healthcheck(Config::from_env()?.listen)? {
            true => Ok(()),
            false => Err("regol-server is not ready".into()),
        },
        Command::Corpus { file, expectations } => corpus(&file, expectations),
    }
}

fn build(
    pbf: PathBuf,
    out: PathBuf,
    memory_limit_mib: Option<u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Best effort only. A cgroup kill may also take the serving process.
    if let Err(e) = builder::prefer_oom_kill() {
        tracing::warn!("cannot raise the build's OOM score: {e}");
    }
    let options = builder::build_options(memory_limit_mib)?;
    let report =
        regol::build::build_pbf_with_options(pbf, out, options).map_err(|e| format!("{e:#}"))?;
    tracing::info!(
        features = report.features,
        tiles = report.tiles,
        "built GOL"
    );
    Ok(())
}

fn corpus(file: &Path, expectations: Option<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    let entries: Vec<Entry> = serde_json::from_slice(&std::fs::read(file)?)?;
    let gol = std::env::var_os(corpus::FIXTURE_GOL_ENV)
        .map_or_else(|| PathBuf::from(corpus::FIXTURE_GOL), PathBuf::from);
    // Only an explicit file: OpenMapX runs its own, possibly newer, corpus,
    // whose entries need not match regol-server's counts for the same ID.
    let expectations: Expectations = match &expectations {
        Some(path) => {
            tracing::info!(file = %path.display(), "minimum element counts");
            serde_json::from_slice(&std::fs::read(path)?)
                .map_err(|e| format!("{}: {e}", path.display()))?
        }
        None => Expectations::default(),
    };
    let failures = corpus::check(&gol, &entries, &expectations)?;
    for (id, reason) in &failures {
        println!("FAIL {id}: {reason}");
    }
    let passed = entries.len() - failures.len();
    println!("{passed} of {} corpus entries passed", entries.len());
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("{} corpus entries failed", failures.len()).into())
    }
}

fn serve(config: Config) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Runtime::new()?;
    let (worker, result) = runtime.block_on(run_server(config))?;
    // Drop remaining connections without waiting indefinitely for blocking queries.
    runtime.shutdown_background();
    worker.join().map_err(|_| "lifecycle thread panicked")?;
    result?;
    Ok(())
}

async fn run_server(
    config: Config,
) -> std::io::Result<(std::thread::JoinHandle<()>, std::io::Result<()>)> {
    use std::{future::IntoFuture, time::Duration};
    const HTTP_GRACE: Duration = Duration::from_secs(3);
    let handle = Arc::new(LibraryHandle::default());
    let progress = Arc::new(Progress::default());
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let lifecycle = Lifecycle::new(
        config.clone(),
        handle.clone(),
        progress.clone(),
        SystemEnv::current()?,
    )?;
    let stopping = lifecycle.stop_flag();
    let (finished, ended) = tokio::sync::oneshot::channel::<()>();
    let worker = std::thread::Builder::new()
        .name("regol-lifecycle".into())
        .spawn(move || {
            lifecycle.run();
            drop(finished);
        })?;
    let interpreter = Interpreter::new(handle, Limits::from_config(&config));
    tracing::info!(listen = %config.listen, "serving");
    let (drain, draining) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, regol_server::router(interpreter, progress))
        .with_graceful_shutdown(async {
            let _ = draining.await;
        })
        .into_future();
    tokio::pin!(server);
    let result = tokio::select! {
        result = &mut server => Some(result),
        _ = shutdown() => None,
        _ = ended => {
            tracing::error!("the GOL lifecycle thread ended; exiting");
            std::process::exit(70);
        }
    };
    stopping.store(true, std::sync::atomic::Ordering::Release);
    worker.thread().unpark();
    let result = match result {
        Some(result) => result,
        None => {
            tracing::info!("shutting down");
            let _ = drain.send(());
            tokio::time::timeout(HTTP_GRACE, &mut server)
                .await
                .unwrap_or_else(|_| {
                    tracing::warn!("HTTP drain timed out, closing remaining connections");
                    Ok(())
                })
        }
    };
    Ok((worker, result))
}

/// SIGTERM or SIGINT. As PID 1 in a container, the process has no default handlers.
async fn shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate()).expect("install a SIGTERM handler");
    let mut interrupt = signal(SignalKind::interrupt()).expect("install a SIGINT handler");
    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
}
