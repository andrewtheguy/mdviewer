mod api;
mod assets;
mod auth;
mod cli;
mod db;
mod error;
mod indexer;
mod jobs;
mod lock;
mod runner;
mod s3;
mod server;
mod text;

use clap::Parser;
use cli::{Cli, Commands};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // A missing .env is fine; settings then come from the real environment.
    let _ = dotenvy::dotenv();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    match Cli::parse().command {
        Commands::Server(args) => server::run(args).await,
        Commands::JobRunner(args) => runner::run(args).await,
        Commands::GenAuth(args) => auth::gen_auth(&args.username),
    }
}
