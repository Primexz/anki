use clap::Subcommand;
use std::{net::SocketAddr, path::PathBuf};

#[derive(Subcommand)]
pub enum Command {
    #[command(flatten)]
    Shared(Box<anki_cli::Command>),
    /// Create local configuration, database and owner token.
    #[command(visible_alias = "bootstrap")]
    Init,
    /// Start the API and web UI.
    Serve {
        #[arg(long)]
        bind: Option<SocketAddr>,
    },
    /// Provision or revoke agent credentials.
    #[command(subcommand, visible_alias = "tokens")]
    Token(Token),
    /// Manage server backups or restore a stopped local server.
    #[command(subcommand, visible_alias = "backups")]
    Backup(Backup),
    /// Import JSON from a file or stdin.
    Import {
        #[arg(default_value = "-")]
        path: PathBuf,
    },
    /// Export JSON to stdout or a new file.
    Export {
        path: Option<PathBuf>,
        #[arg(long, short, conflicts_with = "path")]
        output: Option<PathBuf>,
    },
    /// Rebuild the search index.
    Reindex,
    /// Inspect or control background memory review as the owner.
    Maintenance {
        #[arg(value_parser = ["status", "test", "run", "pause", "resume", "reorganize"])]
        action: String,
    },
    /// Inspect or manage embeddings.
    Embeddings {
        #[arg(default_value = "status")]
        action: String,
    },
}

#[derive(Subcommand)]
pub enum Token {
    /// Print the token once, or save it privately in ANKI_HOME/agent.token.
    Create {
        #[arg(default_value = "agent")]
        name: String,
        #[arg(long,visible_aliases=["save-agent","install"])]
        save: bool,
    },
    List,
    #[command(visible_alias = "delete")]
    Revoke {
        id: String,
    },
}

#[derive(Subcommand)]
pub enum Backup {
    Create,
    Verify {
        path: PathBuf,
    },
    /// Restore a local database offline.
    Restore {
        path: PathBuf,
    },
}
