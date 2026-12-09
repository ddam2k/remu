use anyhow::Result;
use clap::Parser;
use remu::{api, server};
use std::{net::SocketAddr, path::PathBuf};

#[derive(Parser)]
#[command(version, about = "Manage Linux KVM virtual machines over REST")]
struct Options {
    #[arg(long,default_value=api::LISTEN)]
    listen: SocketAddr,
    #[arg(long,default_value=api::ROOT)]
    snapshots: PathBuf,
    #[arg(long)]
    token_file: Option<PathBuf>,
}
#[tokio::main]
async fn main() -> Result<()> {
    let options = Options::parse();
    server::serve(options.listen, options.snapshots, options.token_file).await
}
