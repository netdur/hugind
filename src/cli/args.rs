use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },

    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },

    Model {
        #[command(subcommand)]
        command: ModelCommand,
    },

    Server {
        #[command(subcommand)]
        command: ServerCommand,
    },

    /// Manage skills (installable instruction packages for agents)
    Skill {
        #[command(subcommand)]
        command: SkillCommand,
    },

    Stdio,

    /// Run an ACP (Agent Client Protocol) JSON-RPC 2.0 server over stdio for desktop clients (e.g. Desk420)
    Acp {
        /// Hugind server base URL (local or centralized), e.g. https://llm.company.com/v1 (or set HUGIND_URL)
        #[arg(long)]
        url: Option<String>,

        /// Bearer API key for the Hugind server (or set HUGIND_API_KEY)
        #[arg(long)]
        api_key: Option<String>,

        /// Default model ID (or set HUGIND_MODEL)
        #[arg(long)]
        model: Option<String>,

        /// Maximum agentic turns per prompt
        #[arg(long, default_value_t = 25)]
        max_turns: usize,
    },
}

#[derive(Subcommand, Debug)]
pub enum ConfigCommand {
    List,

    Validate {
        #[arg(default_value = "config.yaml")]
        path: String,
    },

    Info,

    Init {
        name: String,

        #[arg(short, long)]
        model: Option<String>,
    },

    Remove {
        name: String,
    },

    Defaults {
        #[arg(long)]
        hf_token: Option<String>,

        /// Set a key=value pair (can be repeated)
        #[arg(long = "set")]
        set: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum AgentCommand {
    Run {
        path: String,

        #[arg(long)]
        cwd: Option<String>,

        #[arg(long)]
        log_file: Option<String>,

        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    Install {
        path: String,
    },

    Remove {
        name: String,
    },

    List,

    /// Run a multi-agent team with a coordinator that decomposes a goal into tasks
    Team {
        /// The goal to accomplish (inline)
        goal: Option<String>,

        /// Read the goal from a file instead of inline
        #[arg(long)]
        goal_file: Option<std::path::PathBuf>,

        /// Comma-separated list of agent paths (directories with agent.yaml)
        #[arg(long)]
        agents: String,

        /// Backend config name for the coordinator LLM
        #[arg(long)]
        backend: Option<String>,

        /// Maximum concurrent agents (default: 4)
        #[arg(long)]
        concurrency: Option<usize>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ModelCommand {
    List,

    Add {
        repo: Option<String>,

        /// Skip confirmation prompts
        #[arg(short, long)]
        yes: bool,
    },

    Show { repo: String },

    Remove {
        repo: Option<String>,

        /// Skip confirmation prompts
        #[arg(short, long)]
        yes: bool,
    },

    /// Migrate models from old layout (~/.hugind/{user}/{repo}) to new (~/.hugind/models/{user}/{repo})
    Migrate,
}

#[derive(Subcommand, Debug)]
pub enum SkillCommand {
    /// Install a skill from a local path or URL
    Install {
        /// Path to skill directory, SKILL.md file, or URL
        path: String,
    },

    /// List installed skills
    List,

    /// Remove an installed skill
    Remove {
        name: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum ServerCommand {
    Start {
        config: String,

        #[arg(short, long)]
        port: Option<u16>,
    },

    List,

    Stop {
        config: String,
    },
}
