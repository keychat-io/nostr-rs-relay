use clap::Parser;
use std::net::SocketAddr;

#[derive(Parser)]
#[command(about = "A nostr relay written in Rust", author = env!("CARGO_PKG_AUTHORS"), version = env!("CARGO_PKG_VERSION"))]
pub struct CLIArgs {
    #[arg(
        short,
        long,
        help = "Use the <directory> as the location of the database",
        required = false
    )]
    pub db: Option<String>,
    #[arg(
        short,
        long,
        help = "Use the <file name> as the location of the config file",
        required = false
    )]
    pub config: Option<String>,
    #[arg(
        long,
        value_name = "LOOPBACK_SOCKET",
        requires = "config",
        help = "Serve only HTTP catch-up on a loopback socket using the relay config"
    )]
    pub catchup_only: Option<SocketAddr>,
}
