use clap::{Parser, Subcommand};
use std::path::PathBuf;
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}
#[derive(Subcommand)]
enum Command {
    Serve,
    Build {
        pbf: PathBuf,
        out: PathBuf,
        #[arg(long)]
        memory_limit_mib: Option<u64>,
    },
    Healthcheck,
    Corpus {
        file: PathBuf,
    },
}
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    match Cli::parse().command.unwrap_or(Command::Serve) {
        Command::Build {
            pbf,
            out,
            memory_limit_mib,
        } => {
            let memory_limit_bytes = memory_limit_mib
                .map(|n| n.checked_mul(1024 * 1024).ok_or("memory limit overflow"))
                .transpose()?;
            let options = regol::build::BuildOptions {
                memory_limit_bytes,
                ..Default::default()
            };
            let report = regol::build::build_pbf_with_options(pbf, out, options)
                .map_err(|e| format!("{e:#}"))?;
            tracing::info!(
                features = report.features,
                tiles = report.tiles,
                "built GOL"
            );
        }
        Command::Serve => {
            let _config = regol_server::config::Config::from_env()?;
            return Err("serve lifecycle not implemented yet".into());
        }
        Command::Healthcheck => return Err("health endpoint not implemented yet".into()),
        Command::Corpus { .. } => return Err("corpus validation not implemented yet".into()),
    }
    Ok(())
}
