use clap::{Args, Parser, Subcommand};
use std::{net::SocketAddr, path::PathBuf};
use uuid::Uuid;

#[derive(Parser)]
#[command(
    version,
    about = "Persistent memory for coding agents",
    after_help = "Set ANKI_HOME for local files, ANKI_URL for the server and ANKI_TOKEN for bearer auth."
)]
pub struct Cli {
    /// Emit compact JSON, including structured errors on stderr.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Create local configuration, database and owner token.
    #[command(visible_alias = "bootstrap")]
    Init,
    /// Start the API and web UI.
    Serve {
        #[arg(long)]
        bind: Option<SocketAddr>,
    },
    /// Manage project scope in .anki.toml.
    #[command(subcommand)]
    Project(Project),
    /// Provision or revoke agent credentials.
    #[command(subcommand, visible_alias = "tokens")]
    Token(Token),
    /// Record a memory. Pass content as text, '-' or stdin.
    Remember {
        #[command(flatten)]
        fields: Fields,
        #[arg(long)]
        idempotency_key: Option<Uuid>,
    },
    /// List current memories.
    List {
        #[command(flatten)]
        scope: Scope,
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long, default_value = "active")]
        status: String,
    },
    /// Read a memory or one Markdown section.
    Get {
        id: String,
        #[arg(long)]
        section: Option<String>,
    },
    /// Read a Markdown section by heading.
    Section { id: String, heading: String },
    /// Patch only supplied fields.
    Edit {
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        fields: Fields,
    },
    /// Archive without deleting history.
    Archive(Target),
    /// Reactivate a memory, restore an earlier revision, or restore a .db backup offline.
    Restore {
        #[command(flatten)]
        target: Target,
        #[arg(long, visible_aliases=["from-revision","to-revision"])]
        from: Option<u64>,
    },
    /// Preview duplicates and possible maintenance tasks.
    Review {
        #[arg(long)]
        project: Option<String>,
        /// Resume at next_offset from the previous page.
        #[arg(long)]
        offset: Option<u64>,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=500))]
        limit: Option<u32>,
        #[arg(long, value_parser = ["duplicate","similar","contradiction","stale","orphan"])]
        reason: Option<String>,
    },
    /// Merge source into target. Defaults to preview.
    Merge {
        source: String,
        target: String,
        #[arg(long)]
        source_revision: Option<u64>,
        #[arg(long)]
        target_revision: Option<u64>,
        #[arg(long)]
        content: Option<String>,
        #[arg(long, conflicts_with = "content")]
        stdin: bool,
        #[arg(long, conflicts_with = "apply")]
        preview: bool,
        /// Apply the reviewed content with its token and both preview revisions.
        #[arg(long, requires_all = ["source_revision", "target_revision", "preview_token"])]
        apply: bool,
        /// Pass the exact preview_token from the latest reviewed preview.
        #[arg(long, requires = "apply", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        preview_token: Option<String>,
        /// Use a fresh UUID for each operation. Repeat only for identical retries.
        #[arg(long)]
        idempotency_key: Option<Uuid>,
    },
    /// Undo a maintenance operation.
    Undo { id: String },
    /// Add a directed relation.
    Link(Relation),
    /// Remove a directed relation.
    Unlink(Relation),
    /// Browse the graph around a memory.
    Neighbors {
        id: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Search across titles and content.
    Search(Query),
    /// Return context within a token budget.
    Recall(Query),
    /// Show memory revisions, or activity if no ID is given.
    History {
        id: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
        /// Return only revisions strictly older than N.
        #[arg(long, requires = "id", value_parser = clap::value_parser!(u64).range(1..))]
        before: Option<u64>,
    },
    /// Check references against this checkout without uploading source.
    Verify { id: String },
    /// Show server health.
    Status,
    /// Check configuration, credentials, project scope and connectivity.
    Doctor,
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
    /// Generate shell completions on stdout.
    #[command(visible_alias = "completion")]
    Completions { shell: clap_complete::Shell },
    /// Run the MCP stdio service.
    Mcp,
    /// Run coding agent hooks.
    #[command(disable_help_flag = true)]
    Hooks {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum Project {
    /// Create a server project and a new .anki.toml.
    Init {
        name: Option<String>,
    },
    List,
    /// Bind this directory to an existing project by ID or name.
    Use {
        id: String,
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

#[derive(Args)]
pub struct Scope {
    /// Override nearest project with an explicit project ID.
    #[arg(long, short, conflicts_with = "shared")]
    pub project: Option<String>,
    /// Ignore the nearest .anki.toml.
    #[arg(long)]
    pub shared: bool,
}

#[derive(Args)]
pub struct Target {
    pub id: String,
    /// Expected current revision. Defaults to fetching the current revision.
    #[arg(long,visible_aliases=["if-match","expected-revision"])]
    pub revision: Option<u64>,
}

#[derive(Args)]
pub struct Fields {
    #[command(flatten)]
    pub scope: Scope,
    #[arg(long, short)]
    pub title: Option<String>,
    #[arg(long)]
    pub summary: Option<String>,
    #[arg(long, short)]
    pub kind: Option<String>,
    #[arg(long)]
    pub importance: Option<String>,
    #[arg(long, visible_alias = "tags", value_delimiter = ',')]
    pub tag: Vec<String>,
    #[arg(long, conflicts_with = "tag")]
    pub clear_tags: bool,
    /// Markdown content or '-' for stdin.
    pub text: Option<String>,
    #[arg(long, conflicts_with = "text")]
    pub content: Option<String>,
    #[arg(long,conflicts_with_all=["text","content"])]
    pub stdin: bool,
    /// Attach local file metadata and a SHA-256 digest.
    #[arg(long)]
    pub file: Vec<PathBuf>,
    #[arg(long, requires = "file")]
    pub symbol: Option<String>,
    /// Use 'current' to resolve the current Git branch.
    #[arg(long, requires = "file")]
    pub branch: Option<String>,
    /// Use 'current' or HEAD for the checked-out commit.
    #[arg(long,requires="file",num_args=0..=1,default_missing_value="HEAD")]
    pub commit: Option<String>,
    #[arg(long, conflicts_with = "file")]
    pub clear_references: bool,
}

#[derive(Args)]
pub struct Query {
    #[command(flatten)]
    pub scope: Scope,
    #[arg(long, conflicts_with_all=["project","shared"])]
    pub all_projects: bool,
    /// Query text or '-' for stdin.
    pub query: Option<String>,
    #[arg(long, conflicts_with = "query")]
    pub stdin: bool,
    #[arg(long)]
    pub limit: Option<u32>,
    #[arg(long)]
    pub budget: Option<u32>,
    #[arg(long)]
    pub kind: Option<String>,
    #[arg(long)]
    pub tag: Option<String>,
    #[arg(long)]
    pub file: Option<String>,
    #[arg(long)]
    pub symbol: Option<String>,
    #[arg(long)]
    pub branch: Option<String>,
    #[arg(long)]
    pub explain: bool,
    #[arg(long)]
    pub semantic: bool,
}

#[derive(Args)]
pub struct Relation {
    pub source: String,
    pub target: String,
    #[arg(long,default_value="related_to",value_parser=["related_to","depends_on","references","supersedes","contradicts","derived_from"])]
    pub relation: String,
}
