use std::{path::PathBuf, sync::Arc};

use clap::{Parser, Subcommand};
use regol_server::{
    config::Config,
    interpreter::{Interpreter, Limits},
    library::LibraryHandle,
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
    Corpus { file: PathBuf },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    match Cli::parse().command.unwrap_or(Command::Serve) {
        Command::Build {
            pbf,
            out,
            memory_limit_mib,
        } => build(pbf, out, memory_limit_mib),
        Command::Serve => serve(Config::from_env()?),
        Command::Healthcheck => Err("health endpoint not implemented yet".into()),
        Command::Corpus { .. } => Err("corpus validation not implemented yet".into()),
    }
}

fn build(
    pbf: PathBuf,
    out: PathBuf,
    memory_limit_mib: Option<u64>,
) -> Result<(), Box<dyn std::error::Error>> {
    let memory_limit_bytes = memory_limit_mib
        .map(|mib| mib.checked_mul(1024 * 1024).ok_or("memory limit overflow"))
        .transpose()?;
    let options = regol::build::BuildOptions {
        memory_limit_bytes,
        ..Default::default()
    };
    let report =
        regol::build::build_pbf_with_options(pbf, out, options).map_err(|e| format!("{e:#}"))?;
    tracing::info!(
        features = report.features,
        tiles = report.tiles,
        "built GOL"
    );
    Ok(())
}

#[tokio::main]
async fn serve(config: Config) -> Result<(), Box<dyn std::error::Error>> {
    let handle = Arc::new(LibraryHandle::default());
    let interpreter = Interpreter::new(handle, Limits::from_config(&config));
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    tracing::info!(listen = %config.listen, "serving");
    axum::serve(listener, regol_server::router(interpreter)).await?;
    Ok(())
}
