use clap::Parser;
use std::path::PathBuf;

#[cfg(not(feature = "oci"))]
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
pub struct FreighterArgs {
    /// Path to the config file.
    #[arg(short, long)]
    pub config: PathBuf,

    /// Require authenticated registry access and loopback-only listeners.
    #[arg(long)]
    pub private_registry: bool,
}

/// With the `oci` feature the binary also has the `sync` subcommand, so the server's `--config` is required only when no
/// subcommand is given.
#[cfg(feature = "oci")]
#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None, subcommand_negates_reqs = true)]
pub struct FreighterArgs {
    /// Path to the config file.
    #[arg(short, long, required = true)]
    pub config: Option<PathBuf>,

    /// Require authenticated registry access and loopback-only listeners.
    #[arg(long)]
    pub private_registry: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[cfg(feature = "oci")]
#[derive(clap::Subcommand, Debug)]
pub enum Command {
    /// Mirror digest-pinned (or tag-selected) images from upstream registries into a Freighter OCI registry.
    Sync(SyncArgs),
}

#[cfg(feature = "oci")]
#[derive(clap::Args, Debug)]
pub struct SyncArgs {
    /// Path to the sync config file (credentials are named in it as files, never given here).
    #[arg(short, long)]
    pub config: PathBuf,

    /// Parse and check the config and its credential files, make no network request, and exit.
    #[arg(long)]
    pub check: bool,
}
