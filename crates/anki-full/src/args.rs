use clap::Subcommand;
use std::{net::SocketAddr, path::PathBuf};

#[derive(Subcommand)]
pub enum Command {
    #[command(flatten)]
    Shared(Box<anki_cli::Command<Project>>),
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
pub enum Project {
    #[command(flatten)]
    Local(anki_cli::Project),
    /// Rename a project by ID as the owner. Existing bindings keep working.
    Rename { id: String, new_name: String },
    /// Permanently delete a project and all its memories by ID as the owner.
    Delete {
        id: String,
        /// Show counts and the confirmation token without deleting anything.
        #[arg(long, conflicts_with_all = ["confirm_name", "preview_token"])]
        preview: bool,
        /// Supply the exact name from a reviewed preview instead of prompting.
        #[arg(long, requires = "preview_token", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        confirm_name: Option<String>,
        /// Supply the preview_token from the same preview.
        #[arg(long, requires = "confirm_name", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        preview_token: Option<String>,
        #[arg(from_global)]
        json: bool,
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
