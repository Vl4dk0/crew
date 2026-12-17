use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::error::Error;
use crate::id::{EFFORTS, Provider};
use crate::job::{self, NewJob};
use crate::tier::{self, Tier};

/// One CLI over the agent runners, named jobs, machine load, and credit usage.
#[derive(Debug, Parser)]
#[command(
    name = "crew",
    version,
    about = "Run agent CLIs, named jobs, machine load, and credit usage",
    long_about = "crew is one binary over claude, gemini, grok, codex, and pi.\n\
        \n\
        Start with `crew models` for the tier table, then \
        `crew <provider> fast \"...\"`. A tier picks the model. An effort \
        word after it (low, medium, high, max) is sent on its own. The \
        default effort is medium. Every run has full autonomy.\n\
        \n\
        Run exit codes: 0 ok, 75 usage/quota/rate/credit limit, 124 timeout, \
        125 denied tool or incomplete run, 127 CLI missing.\n\
        `job wait` exits 90 when its time limit passes and 91 when a job stalls.\n\
        \n\
        `crew help <command>` and `<command> --help` print the same text.\n\
        \n\
        Agents\n  \
        claude\n  \
        gemini    aliases: agy, antigravity\n  \
        grok\n  \
        codex     aliases: gpt, chatgpt\n  \
        pi\n\
        \n\
        Custom agents come from config.toml \
        ($XDG_CONFIG_HOME/crew/config.toml, or ~/.config/crew/config.toml). \
        An [agents.<name>] table with base = \"pi\" and a command array \
        runs that command with the same flags as `crew pi`.\n\
        \n\
        Jobs\n  \
        job       run, ls, show, result, log, wait, resume, stop\n\
        \n\
        Machine\n  \
        load      CPU, memory, GPU, and running agents per provider\n  \
        usage     plans, quota bars, resets\n  \
        update    each CLI's own updater, then crew\n\
        \n\
        Config\n  \
        models    the tier table\n  \
        skill     print the bundled skill, or install it for one harness\n\
        \n\
        Other machines\n  \
        crew @<host> <args...> runs the command on another machine over SSH \
        when configured in config.toml:\n  \
        [hosts.home]\n  \
        ssh = \"home\"\n  \
        path = [\"~/.cargo/bin\", \"~/.local/bin\", \"~/.grok/bin\"]",
    after_long_help = "Examples:\n  \
        crew models\n  \
        crew grok fast \"Reply with the single word pong\"\n  \
        crew job run demo grok fast high \"Reply with the single word pong\"\n  \
        crew job wait demo\n  \
        crew load\n  \
        crew usage\n  \
        crew update\n  \
        crew skill\n  \
        crew @home load",
    arg_required_else_help = true,
    disable_help_subcommand = false
)]
pub struct Cli {
    /// Internal. Re-exec'd by `crew job run` as the detached supervisor.
    #[arg(long, hide = true)]
    supervise: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(
        about = "Run Claude Code",
        long_about = "Run the claude CLI. Use this for a foreground task. \
            For a detached run, use `crew job run <name> claude ...` instead.",
        after_long_help = "Examples:\n  \
            crew claude fast \"Reply with the single word pong\"\n  \
            crew claude fast max \"Read the plan and list the risks\"\n  \
            crew claude -C ~/Projects/crew \"What does src/tier.rs decide?\""
    )]
    Claude(ProviderArgs),
    #[command(
        about = "Run the Gemini CLI (agy)",
        long_about = "Run agy. Aliases: antigravity, agy. A tier names a base \
            model (gemini-4-hydrogen, gemini-4-neon, gemini-4-argon, gemini-3.8-flash) and the effort is appended \
            to that slug. A user -m that already ends in -low, -medium, \
            -high, or -xhigh is kept, and an effort word is warned and not applied. \
            Any other model is passed --effort. A deadline kills the process \
            group. The partial transcript is kept.",
        after_long_help = "Examples:\n  \
            crew gemini fast \"Reply with the single word pong\"\n  \
            crew agy \"Summarize src/cli.rs\"\n  \
            crew gemini -m gemini-3.8-flash-high \"Look at the last commit\"",
        visible_alias = "antigravity",
        visible_alias = "agy"
    )]
    Gemini(GeminiArgs),
    #[command(
        about = "Run the Grok CLI",
        long_about = "Run grok. A tier only selects the model \
            (grok-4.5, grok-4.6, grok-4.7). \
            Effort is its own word and is always sent. The default is medium. \
            max is sent as xhigh, or high on grok-4.5.",
        after_long_help = "Examples:\n  \
            crew grok fast \"Reply with the single word pong\"\n  \
            crew grok fast high \"Review the diff\"\n  \
            crew grok -n 4 \"List the files in src/\""
    )]
    Grok(GrokArgs),
    #[command(
        about = "Run Codex",
        long_about = "Run codex. Aliases: gpt, chatgpt. Effort is always sent. \
            The default is medium. User-facing max is sent as ultra, except on \
            gpt-6-luna, which stays max.",
        after_long_help = "Examples:\n  \
            crew codex fast \"Reply with the single word pong\"\n  \
            crew codex -m gpt-6-luna \"Explain src/tier.rs\"",
        visible_alias = "gpt",
        visible_alias = "chatgpt"
    )]
    Codex(CodexArgs),
    #[command(
        about = "Run the pi coding agent",
        long_about = "Run pi. There are no built-in pi tiers, because the \
            models depend on the user's pi setup. A tier needs a \
            [tiers.pi.<tier>] row in config.toml. Effort maps onto pi \
            --thinking (low, medium, high, max) and is always sent. The \
            default is medium. -r is pi --session. -C is the child's working directory.",
        after_long_help = "Examples:\n  \
            crew pi \"Reply with the single word pong\"\n  \
            crew pi -m provider/model high \"Look at the last commit\"\n  \
            crew pi -C ~/Projects/crew \"What does src/tier.rs decide?\""
    )]
    Pi(PiArgs),
    /// A name from config.toml that is not one of the built-in commands.
    #[command(external_subcommand)]
    External(Vec<String>),
    #[command(
        about = "Run, list, and resume named background jobs",
        long_about = "Detach a provider run under a name and pick it up later. \
            The store is $CREW_HOME or ~/.local/share/crew. Status is derived \
            from the process and the recorded exit, not stored as a field. \
            `job queue` delivers after the current turn. `job steer` delivers now.",
        after_long_help = "Examples:\n  \
            crew job run demo grok fast \"Reply with the single word pong\"\n  \
            crew job ls\n  \
            crew job wait demo\n  \
            crew job result demo"
    )]
    Job(JobArgs),
    #[command(
        about = "Show CPU, memory, GPU, and running agents per provider",
        long_about = "One machine line, then a line for each provider (claude, gemini, \
            grok, codex, pi) and each custom agent that has running crew processes, \
            with their count and pids. Idle names are not listed. A custom agent \
            is shown under its own name. Foreground runs and detached jobs each \
            count once. GPU is the macOS accelerator, or each Linux DRM card.",
        after_long_help = "Examples:\n  crew load"
    )]
    Load,
    #[command(
        about = "Show plan and quota bars",
        long_about = "Providers are sorted by least-used maximum window. A figure is shown \
            only when its source states it; anything a provider does not report \
            is left out, not estimated or read from config.\n\
            \n\
            Claude: exact utilization and reset of the 5h, weekly, and opus/sonnet \
            weekly windows from Claude Code's `get_usage` control request. \
            Codex: the ChatGPT usage API. Antigravity: `agy -p /usage`. Grok: the \
            billing API.\n\
            \n\
            The plan name is organizationType in ~/.claude.json (Max 5x or 20x \
            from its rate-limit tier), chatgpt_plan_type in the local Codex login, \
            and subscription_tier_display in ~/.grok/settings_cache.json. A price \
            is shown only for a plan with one public monthly list price: Claude \
            Free ($0), Pro ($20), Max 5x ($100), Max 20x ($200), and Codex Free \
            ($0), Plus ($20), and Go ($8). Codex Pro and Grok show the name \
            alone, since the login does not say which price tier it is. \
            Antigravity reports no plan, so it has none. A probe that fails shows \
            its error (Antigravity caches probe output for 120s; no stale fallback \
            is used on error).",
        after_long_help = "Examples:\n  crew usage"
    )]
    Usage,
    #[command(
        about = "Update each harness CLI, then crew",
        long_about = "Run each CLI's own updater: `claude update`, `codex update`, \
            `grok update`, `agy update`, and `pi update --self`, even while crew \
            agents of that provider are running. A process that already loaded \
            the old binary keeps it. A missing binary is reported and skipped. \
            crew is updated last from the git URL `cargo install` recorded. A \
            path install is left untouched. pi has no account quota, so \
            `crew usage` does not show it. Custom agents are skipped here: \
            they are pi, which is updated once.",
        after_long_help = "Examples:\n  crew update"
    )]
    Update,
    #[command(
        about = "Print the crew skill, or install it for one harness",
        long_about = "With no harness, print the skill on stdout. With \
            claude, codex, grok, gemini, or pi, ask on the terminal before \
            writing SKILL.md at that harness's default skills path. Enter \
            accepts. The skills folder is created if it is missing. If stdin \
            is not a terminal, exit 2.",
        after_long_help = "Examples:\n  \
            crew skill\n  \
            crew skill claude\n  \
            crew skill > skill.md"
    )]
    Skill {
        /// claude, codex, grok, gemini, or pi. Omit it to print the skill.
        #[arg(value_name = "HARNESS")]
        harness: Option<String>,
    },
    #[command(
        about = "Print the tier table",
        long_about = "Print provider, tier, model, and whether the row is \
            built in or from config.toml. The file is \
            $XDG_CONFIG_HOME/crew/config.toml, or ~/.config/crew/config.toml. \
            A missing file changes nothing. A row under [tiers] overrides \
            that one built-in row. pi and custom agents have no built-in \
            rows; they are listed only when config.toml defines them. \
            Effort remaps from [effort.<name>] are listed under the table.",
        after_long_help = "Examples:\n  crew models"
    )]
    Models,
}

#[derive(Debug, Args)]
struct ProviderArgs {
    #[command(flatten)]
    shared: SharedArgs,
    #[command(flatten)]
    dirs: AddDirArgs,
    /// JSON schema. `{...}` is the schema text. Anything else is a file path, with `~` expanded.
    #[arg(long)]
    schema: Option<String>,
    /// Print the CLI's own raw output instead of extracting the result. Does not skip crew's success checks.
    #[arg(long)]
    raw: bool,
    /// Drop web search and web fetch from the tool list.
    #[arg(long)]
    no_web: bool,
}

#[derive(Debug, Args)]
struct GeminiArgs {
    #[command(flatten)]
    shared: SharedArgs,
    #[command(flatten)]
    dirs: AddDirArgs,
    /// Named agy agent. With no -m, the tier model is not sent.
    #[arg(long)]
    agent: Option<String>,
    /// Pass agy's --sandbox.
    #[arg(long)]
    sandbox: bool,
    /// JSON schema. `{...}` is the schema text. Anything else is a file path, with `~` expanded.
    #[arg(long)]
    schema: Option<String>,
}

#[derive(Debug, Args)]
struct GrokArgs {
    #[command(flatten)]
    shared: SharedArgs,
    /// JSON schema. `{...}` is the schema text. Anything else is a file path, with `~` expanded.
    #[arg(long)]
    schema: Option<String>,
    /// Print grok's own raw output and skip crew's success check.
    #[arg(long)]
    raw: bool,
    /// Pass --disable-web-search.
    #[arg(long)]
    no_web: bool,
    /// Stop after this many turns. Maps to grok --max-turns.
    #[arg(short = 'n', long = "max-turns")]
    max_turns: Option<u32>,
}

#[derive(Debug, Args)]
struct PiArgs {
    #[command(flatten)]
    shared: SharedArgs,
}

#[derive(Debug, Args)]
struct CodexArgs {
    #[command(flatten)]
    shared: SharedArgs,
    #[command(flatten)]
    dirs: AddDirArgs,
    /// Path to a JSON schema file passed through to codex's --output-schema.
    #[arg(long)]
    schema: Option<String>,
    /// Print codex's own raw output instead of extracting the final message. Does not skip crew's success checks.
    #[arg(long)]
    raw: bool,
}

/// Run deadline when the user does not pass `--timeout`.
/// Clap, the invocation built for tests, and the gemini print-timeout all read this.
pub const DEFAULT_TIMEOUT_SECS: f64 = 7200.0;

#[derive(Debug, Args)]
struct SharedArgs {
    /// Override the tier model. Passed through. Claude short names: haiku, sonnet, opus, fable.
    #[arg(short = 'm', long)]
    model: Option<String>,
    /// Seconds before the process group is killed. Default 7200 (2 hours). Must be finite and > 0. Codex is SIGKILL immediately. The others get SIGTERM, then SIGKILL after 5 seconds. Output already produced is kept. The exit code is 124.
    #[arg(short = 't', long, default_value_t = DEFAULT_TIMEOUT_SECS)]
    timeout: f64,
    /// Working directory for the child. Maps to the CLI's own cwd flag where it has one.
    #[arg(short = 'C', long)]
    cwd: Option<PathBuf>,
    /// Resume this session id, the one crew printed as SESSION_ID. Claude, Codex, and pi reject -r together with -c. Pi sends it as --session. Grok keeps -r and drops -c. Gemini forwards both.
    #[arg(short = 'r', long)]
    resume: Option<String>,
    /// Resume the most recent session. Claude and Codex reject this together with -r. Grok ignores it when -r is set. Gemini forwards it.
    #[arg(short = 'c', long = "continue")]
    continue_session: bool,
    /// Tier, then effort, then one prompt. Tier is fast, medium, smart, or max. Effort is low, medium, high, or max. A word that is only an effort (low, high) sets effort and leaves the model at the medium tier. A single medium or max is the tier, because the tier slot is checked first. The old word balanced is an error. Omit the prompt, or pass -, to read stdin.
    #[arg(num_args = 0..=3, value_name = "[TIER] [EFFORT] [PROMPT]")]
    words: Vec<String>,
}

#[derive(Debug, Args, Default)]
struct AddDirArgs {
    /// Extra directory the CLI may read. Repeatable. grok rejects this flag.
    #[arg(long = "add-dir")]
    add_dir: Vec<PathBuf>,
}

/// Parsed provider invocation. Runners turn this into one CLI's argv.
#[derive(Debug, Clone, PartialEq)]
pub struct Invocation {
    pub provider: Provider,
    pub tier: Option<Tier>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub timeout_secs: f64,
    pub cwd: Option<PathBuf>,
    pub resume: Option<String>,
    pub continue_session: bool,
    pub prompt: Option<String>,
    pub add_dir: Vec<PathBuf>,
    pub schema: Option<String>,
    pub raw: bool,
    pub no_web: bool,
    pub max_turns: Option<u32>,
    pub agent: Option<String>,
    pub sandbox: bool,
    /// Set when the command name is a config.toml agent rather than `pi`.
    pub user_agent: Option<String>,
}

#[derive(Debug, Args)]
struct JobArgs {
    #[command(subcommand)]
    command: JobCommand,
}

#[derive(Debug, Subcommand)]
enum JobCommand {
    #[command(
        about = "Detach a provider run under a name",
        long_about = "Start `crew <provider> ...` in the background and print the name. \
            The flags after the provider are the same flags as a foreground run. \
            Pass --after <job> (before or after the provider) to wait in state `waiting` \
            until <job> ends `ok` (exit 0, after any queued/steered turns); otherwise the \
            job ends as `skipped` (exit 1). Timeout `-t` counts from when the agent starts.",
        after_long_help = "Examples:\n  \
            crew job run demo grok fast high \"Reply with the single word pong\"\n  \
            crew job run audit claude -C ~/Projects/crew \"List the risky spots\"\n  \
            crew job run review grok -C ~/Projects/crew --after audit \"Review the findings\""
    )]
    Run(JobRunArgs),
    #[command(
        about = "List jobs, oldest first",
        override_usage = "crew job ls [OPTIONS] [STATUS]... [MINUTES | +MINUTES]",
        long_about = "Print name, derived status, wrapper (provider), model, and age. \
            Status is waiting, running, lost, stopped, skipped, ok, timeout, unclean, or failed.\n\
            \n\
            With no arguments, list running and waiting jobs, and jobs that ended in the last 24 hours. \
            Give one or more STATUS words to list jobs in any of them, with no time limit. \
            A number is the time a job has been in its status: MINUTES means less than that, \
            +MINUTES means more. A running job counts from its start, a waiting job from its creation, \
            an ended job from its end. A lost job has no end, so it counts from its last sign of life \
            (the later of its last step and its last record write).\n\
            \n\
            Jobs that ended more than 30 days ago are deleted when a job starts.",
        after_long_help = "Examples:\n  \
            crew job ls\n  \
            crew job ls stopped\n  \
            crew job ls stopped 30\n  \
            crew job ls running +30\n  \
            crew job ls failed timeout 60\n  \
            crew job ls 30 --json"
    )]
    Ls {
        /// Status words, then an optional MINUTES or +MINUTES.
        #[arg(value_name = "FILTER")]
        filter: Vec<String>,
        /// Print one JSON array instead of the table.
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Show one job's record and derived status",
        long_about = "Print the stored record. The status line is computed, not stored. \
            Delivered queue and steer messages are listed, one line each.",
        after_long_help = "Examples:\n  crew job show demo\n  crew job show demo --json"
    )]
    Show {
        /// Job name.
        #[arg(value_name = "NAME")]
        name: String,
        /// Print the record as JSON, including the derived status.
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Print a finished job's stdout",
        long_about = "Exit 2 while the job is running. Exit 3 when the supervisor \
            is gone without a recorded exit (a lost job). `job wait` returns 1 \
            for that same job. Refuses a symlink. After queued messages, this is \
            the last turn's answer.",
        after_long_help = "Examples:\n  crew job result demo"
    )]
    Result {
        /// Job name.
        #[arg(value_name = "NAME")]
        name: String,
    },
    #[command(
        about = "Print the tail of a job's stderr",
        long_about = "Stderr holds the session id line and crew's own notes. Stdout already produced follows, including after a timeout. Default is 20 lines of each.",
        after_long_help = "Examples:\n  crew job log demo\n  crew job log demo -n 50"
    )]
    Log {
        /// Job name.
        #[arg(value_name = "NAME")]
        name: String,
        /// How many lines from the end. Default 20.
        #[arg(short = 'n', default_value_t = 20)]
        lines: usize,
    },
    #[command(
        about = "Print the live steps of a job",
        long_about = "Print the last 15 lines written while the job runs. \
            A line appears when a tool starts and when the answer is ready. \
            A finished job also prints its status.",
        after_long_help = "Examples:\n  crew job peek demo"
    )]
    Peek {
        /// Job name.
        #[arg(value_name = "NAME")]
        name: String,
    },
    #[command(
        about = "Block until the named jobs finish, a time limit passes, or one stalls",
        override_usage = "crew job wait [OPTIONS] <NAME>... [MINUTES]",
        long_about = "Exit with the job's code. A stopped job returns 130. \
            A skipped job returns 1. A lost job has no recorded exit: it returns 1 \
            and stderr says it was lost (`job result` exits 3). An unknown name is exit 2. --timeout expiring is exit 4.\n\
            \n\
            A trailing whole number is a time limit in MINUTES for the whole wait, even \
            when a job has that name. Exit 90 when it passes. Exit 91 when a running \
            job reaches 15, 30, 45... minutes with no new step. Both print each unfinished job's \
            run time and last 5 steps, and leave the jobs running. A job's own exit \
            90 or 91 is returned as 1.",
        after_long_help = "Examples:\n  \
            crew job wait demo\n  \
            crew job wait demo 120\n  \
            crew job wait one two --any\n  \
            crew job wait demo --timeout 600"
    )]
    Wait {
        /// One or more job names, then an optional time limit in minutes.
        #[arg(value_name = "NAME")]
        names: Vec<String>,
        /// Return when the first named job finishes, and print that name.
        #[arg(long)]
        any: bool,
        /// Give up after this many seconds. Exit 4.
        #[arg(long)]
        timeout: Option<u64>,
    },
    #[command(
        about = "Start <name>.2 (then .3, ...) in the parent's directory",
        long_about = "Holds the parent's resume.lock while the child name is chosen. \
            The child gets the parent's flags, -C of the parent's directory, \
            and -r of the parent's session id. Pass a new prompt, or omit it to read stdin.",
        after_long_help = "Examples:\n  \
            crew job resume demo \"Look at the tests you skipped\"\n  \
            cat prompt.txt | crew job resume demo"
    )]
    Resume {
        /// Parent job name.
        #[arg(value_name = "NAME")]
        name: String,
        /// New prompt. Omit it to read stdin. At most one argument.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        prompt: Vec<String>,
    },
    #[command(
        about = "Stop a running job",
        long_about = "SIGTERM the supervisor. It SIGTERMs the child group, waits 10 seconds, \
            then SIGKILL. The stored exit is the raw signal code (143 or 137). \
            `crew job wait` returns 130 for a stopped job.",
        after_long_help = "Examples:\n  crew job stop demo"
    )]
    Stop {
        /// Job name.
        #[arg(value_name = "NAME")]
        name: String,
    },
    #[command(
        about = "Deliver a message after the current turn",
        long_about = "Append a message to a running job. The supervisor runs it \
            in the same session after the current turn exits 0. The job name \
            does not change. Pass the message, or omit it to read stdin.",
        after_long_help = "Examples:\n  \
            crew job queue demo \"Also check the tests\"\n  \
            cat note.txt | crew job queue demo"
    )]
    Queue {
        /// Job name.
        #[arg(value_name = "NAME")]
        name: String,
        /// Message. Omit it to read stdin. At most one argument.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        message: Vec<String>,
    },
    #[command(
        about = "Deliver a message into the current turn",
        long_about = "Send a message into a running job now. Claude, pi, and Codex \
            keep the current step. Grok and Gemini stop that step \
            and resume the session with the message. A message that arrives after \
            the turn has ended is queued. Pass the message, or omit it to read stdin.",
        after_long_help = "Examples:\n  \
            crew job steer demo \"Stop and answer with the word done\"\n  \
            cat note.txt | crew job steer demo"
    )]
    Steer {
        /// Job name.
        #[arg(value_name = "NAME")]
        name: String,
        /// Message. Omit it to read stdin. At most one argument.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        message: Vec<String>,
    },
}

#[derive(Debug, Args)]
struct JobRunArgs {
    /// Free-text note stored on the job. Not sent to the provider.
    #[arg(long)]
    note: Option<String>,
    /// Wait for this job to finish with status ok before starting the agent.
    #[arg(long, value_name = "JOB")]
    after: Option<String>,
    /// Job name. Must match ^[a-z0-9][a-z0-9._-]{0,63}$.
    #[arg(value_name = "NAME")]
    name: String,
    /// claude, gemini (agy, antigravity), grok, codex (gpt, chatgpt), pi, or a custom agent.
    #[arg(value_name = "PROVIDER")]
    provider: String,
    /// Wrapper flags and the prompt. Passed through to `crew <provider>`.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    trailing: Vec<String>,
}

pub fn run_from_env() -> Result<i32, Error> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = crate::remote::maybe_dispatch(&args)? {
        return Ok(code);
    }
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let code = err.exit_code();
            err.print().ok();
            return Ok(code);
        }
    };
    dispatch(cli)
}

fn dispatch(cli: Cli) -> Result<i32, Error> {
    if let Some(name) = cli.supervise {
        if cli.command.is_some() {
            return Err(Error::new(2, "--supervise takes no subcommand"));
        }
        return job::supervise(&name);
    }
    match cli.command {
        None => Err(Error::new(2, "missing command")),
        Some(Command::Load) => crate::load::print_load(),
        Some(Command::Usage) => crate::usage::print_usage(),
        Some(Command::Update) => crate::update::run(),
        Some(Command::Models) => tier::print(),
        Some(Command::Skill { harness }) => crate::skill::run(harness.as_deref()),
        Some(Command::Job(args)) => dispatch_job(args),
        Some(Command::Claude(args)) => crate::providers::execute(&invocation_from_claude(args)?),
        Some(Command::Gemini(args)) => crate::providers::execute(&invocation_from_gemini(args)?),
        Some(Command::Grok(args)) => crate::providers::execute(&invocation_from_grok(args)?),
        Some(Command::Codex(args)) => crate::providers::execute(&invocation_from_codex(args)?),
        Some(Command::Pi(args)) => crate::providers::execute(&invocation_from_pi(args)?),
        Some(Command::External(args)) => dispatch_external(args),
    }
}

fn dispatch_external(args: Vec<String>) -> Result<i32, Error> {
    let mut args = args.into_iter();
    let Some(name) = args.next() else {
        return Err(Error::new(2, "missing command"));
    };
    let trailing: Vec<String> = args.collect();
    if trailing.iter().any(|arg| arg == "--help" || arg == "-h") {
        crate::outln!(
            "{name} is a custom agent from {}. It takes the same arguments as `crew pi`.",
            crate::config::config_path().display()
        );
        let mut command = <Cli as clap::CommandFactory>::command();
        let pi = command
            .find_subcommand_mut("pi")
            .ok_or_else(|| Error::new(2, "pi help is missing"))?;
        if let Err(err) = pi.print_long_help()
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(Error::new(2, format!("cannot print help: {err}")));
        }
        return Ok(0);
    }
    let invocation = parse_command(&name, &trailing)?;
    crate::providers::execute(&invocation)
}

fn dispatch_job(args: JobArgs) -> Result<i32, Error> {
    match args.command {
        JobCommand::Run(args) => {
            let (after, trailing) = split_after_flag(args.after, &args.trailing)?;
            // Reject a trailing command that is not a legal invocation.
            let _ = parse_command(&args.provider, &trailing)?;
            job::run(NewJob {
                name: args.name,
                provider: args.provider,
                note: args.note,
                after,
                trailing,
            })
        }
        JobCommand::Ls { filter, json } => job::ls(&filter, json),
        JobCommand::Show { name, json } => job::show(&name, json),
        JobCommand::Result { name } => job::result(&name),
        JobCommand::Log { name, lines } => job::log(&name, lines),
        JobCommand::Peek { name } => job::peek(&name),
        JobCommand::Wait {
            mut names,
            any,
            timeout,
        } => {
            let minutes = take_minutes(&mut names)?;
            if names.is_empty() {
                return Err(Error::new(2, "job wait needs at least one name"));
            }
            job::wait(&names, minutes, any, timeout)
        }
        JobCommand::Resume { name, prompt } => {
            let prompt = match prompt.as_slice() {
                [] => None,
                [one] => Some(one.clone()),
                _ => {
                    return Err(Error::new(2, "job resume takes at most one prompt"));
                }
            };
            job::resume(&name, prompt)
        }
        JobCommand::Stop { name } => job::stop(&name),
        JobCommand::Queue { name, message } => job::queue(&name, &message),
        JobCommand::Steer { name, message } => job::steer(&name, &message),
    }
}

/// The trailing whole number of `job wait`, which wins over a job of that name.
fn take_minutes(names: &mut Vec<String>) -> Result<Option<u64>, Error> {
    let Some(last) =
        names.pop_if(|last| !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()))
    else {
        return Ok(None);
    };
    last.parse()
        .map(Some)
        .map_err(|_| Error::new(2, format!("time limit {last} is too large")))
}

/// Flags on provider invocations that consume the following token as a value.
pub(crate) fn takes_flag_value(token: &str) -> bool {
    matches!(
        token,
        "-m" | "--model"
            | "-t"
            | "--timeout"
            | "-C"
            | "--cwd"
            | "-r"
            | "--resume"
            | "--add-dir"
            | "--schema"
            | "-n"
            | "--max-turns"
            | "--agent"
    )
}

/// Extract `--after <job>` / `--after=<job>` when placed after `<name> <provider>`.
fn split_after_flag(
    initial: Option<String>,
    trailing: &[String],
) -> Result<(Option<String>, Vec<String>), Error> {
    let mut after = initial;
    let mut out = Vec::with_capacity(trailing.len());
    let mut i = 0;
    while i < trailing.len() {
        let token = &trailing[i];
        if token == "--" {
            out.extend(trailing[i..].iter().cloned());
            break;
        }
        if token == "--after" {
            if after.is_some() {
                return Err(Error::new(2, "--after cannot be passed more than once"));
            }
            let Some(val) = trailing.get(i + 1) else {
                return Err(Error::new(2, "--after requires a job name"));
            };
            after = Some(val.clone());
            i += 2;
            continue;
        }
        if let Some(val) = token.strip_prefix("--after=") {
            if after.is_some() {
                return Err(Error::new(2, "--after cannot be passed more than once"));
            }
            after = Some(val.to_string());
            i += 1;
            continue;
        }
        out.push(token.clone());
        if takes_flag_value(token)
            && !token.contains('=')
            && let Some(val) = trailing.get(i + 1)
        {
            out.push(val.clone());
            i += 2;
            continue;
        }
        i += 1;
    }
    Ok((after, out))
}

/// Parse `crew job run <name> <command> ...` for a built-in provider or a custom agent.
pub fn parse_command(name: &str, trailing: &[String]) -> Result<Invocation, Error> {
    if let Ok(provider) = name.parse::<Provider>() {
        return parse_trailing(provider, trailing);
    }
    if tier::agent(name)?.is_none() {
        return Err(Error::new(
            2,
            format!("unknown provider {name} (claude, gemini, grok, codex, pi)"),
        ));
    }
    let mut invocation = parse_trailing(Provider::Pi, trailing)?;
    invocation.user_agent = Some(name.to_string());
    Ok(invocation)
}

/// Parse the trailing words of `crew job run` as `crew <provider> ...`.
pub fn parse_trailing(provider: Provider, trailing: &[String]) -> Result<Invocation, Error> {
    let mut argv = vec!["crew".to_string(), provider.as_str().to_string()];
    argv.extend(trailing.iter().cloned());
    let cli = Cli::try_parse_from(argv).map_err(|err| Error::new(2, err.to_string()))?;
    match (provider, cli.command) {
        (Provider::Claude, Some(Command::Claude(args))) => invocation_from_claude(args),
        (Provider::Gemini, Some(Command::Gemini(args))) => invocation_from_gemini(args),
        (Provider::Grok, Some(Command::Grok(args))) => invocation_from_grok(args),
        (Provider::Codex, Some(Command::Codex(args))) => invocation_from_codex(args),
        (Provider::Pi, Some(Command::Pi(args))) => invocation_from_pi(args),
        _ => Err(Error::new(
            2,
            "job run trailing args are not a provider invocation",
        )),
    }
}

struct RunWords {
    tier: Option<Tier>,
    effort: Option<String>,
    prompt: Option<String>,
}

/// Tier slot first, then effort, then one prompt.
///
/// `max` and `medium` are both a tier and an effort. The tier slot is
/// checked first, so a lone `medium` is the medium model and a lone `max`
/// is the max model. Max effort on the medium model is `medium max`.
fn split_run_words(words: &[String]) -> Result<RunWords, Error> {
    let mut rest = words;
    let mut tier = None;
    if let Some((first, tail)) = rest.split_first() {
        // The old tier word is not a prompt. Scripts that still say it
        // should fail here instead of running the medium model silently.
        reject_retired_tier(first)?;
        if let Some(parsed) = tier::parse_name(first) {
            tier = Some(parsed);
            rest = tail;
        }
    }
    let mut effort = None;
    if let Some((first, tail)) = rest.split_first() {
        reject_retired_tier(first)?;
        if EFFORTS.contains(&first.as_str()) {
            effort = Some(first.clone());
            rest = tail;
        }
    }
    let prompt = match rest {
        [] => None,
        [prompt] => Some(prompt.clone()),
        _ => {
            return Err(Error::new(
                2,
                "too many arguments; a tier and an effort come before one prompt",
            ));
        }
    };
    Ok(RunWords {
        tier,
        effort,
        prompt,
    })
}

fn reject_retired_tier(word: &str) -> Result<(), Error> {
    if word != "balanced" {
        return Ok(());
    }
    let words = Tier::all()
        .iter()
        .map(|tier| tier.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Err(Error::new(
        2,
        format!("unknown tier \"balanced\" ({words})"),
    ))
}

fn finish(
    provider: Provider,
    shared: SharedArgs,
    add_dir: Vec<PathBuf>,
    extra: Extra,
) -> Result<Invocation, Error> {
    if !shared.timeout.is_finite() || shared.timeout <= 0.0 {
        return Err(Error::new(2, "timeout must be a positive finite number"));
    }
    let RunWords {
        tier,
        effort,
        prompt,
    } = split_run_words(&shared.words)?;
    // Claude, codex, and pi reject both. Grok keeps -r and drops -c. Gemini forwards both.
    if shared.resume.is_some()
        && shared.continue_session
        && matches!(provider, Provider::Claude | Provider::Codex | Provider::Pi)
    {
        return Err(Error::new(2, "pass -r or -c, not both"));
    }
    Ok(Invocation {
        provider,
        tier,
        model: shared.model,
        effort,
        timeout_secs: shared.timeout,
        cwd: shared.cwd,
        resume: shared.resume,
        continue_session: shared.continue_session,
        prompt,
        add_dir,
        schema: extra.schema,
        raw: extra.raw,
        no_web: extra.no_web,
        max_turns: extra.max_turns,
        agent: extra.agent,
        sandbox: extra.sandbox,
        user_agent: None,
    })
}

#[derive(Default)]
struct Extra {
    schema: Option<String>,
    raw: bool,
    no_web: bool,
    max_turns: Option<u32>,
    agent: Option<String>,
    sandbox: bool,
}

fn invocation_from_claude(args: ProviderArgs) -> Result<Invocation, Error> {
    let dirs = args.dirs.add_dir;
    finish(
        Provider::Claude,
        args.shared,
        dirs,
        Extra {
            schema: args.schema,
            raw: args.raw,
            no_web: args.no_web,
            ..Extra::default()
        },
    )
}

fn invocation_from_gemini(args: GeminiArgs) -> Result<Invocation, Error> {
    let dirs = args.dirs.add_dir;
    finish(
        Provider::Gemini,
        args.shared,
        dirs,
        Extra {
            agent: args.agent,
            sandbox: args.sandbox,
            schema: args.schema,
            ..Extra::default()
        },
    )
}

fn invocation_from_grok(args: GrokArgs) -> Result<Invocation, Error> {
    finish(
        Provider::Grok,
        args.shared,
        Vec::new(),
        Extra {
            schema: args.schema,
            raw: args.raw,
            no_web: args.no_web,
            max_turns: args.max_turns,
            ..Extra::default()
        },
    )
}

fn invocation_from_pi(args: PiArgs) -> Result<Invocation, Error> {
    finish(Provider::Pi, args.shared, Vec::new(), Extra::default())
}

fn invocation_from_codex(args: CodexArgs) -> Result<Invocation, Error> {
    let dirs = args.dirs.add_dir;
    finish(
        Provider::Codex,
        args.shared,
        dirs,
        Extra {
            schema: args.schema,
            raw: args.raw,
            ..Extra::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    fn parse(args: &[&str]) -> Result<Invocation, Error> {
        let trailing: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let provider = if args.first().copied() == Some("codex") {
            Provider::Codex
        } else if args.first().copied() == Some("grok") {
            Provider::Grok
        } else if args.first().copied() == Some("gemini") || args.first().copied() == Some("agy") {
            Provider::Gemini
        } else {
            Provider::Claude
        };
        let rest = trailing.get(1..).unwrap_or(&[]).to_vec();
        parse_trailing(provider, &rest)
    }

    #[test]
    fn grok_rejects_add_dir() {
        let err = parse(&["grok", "--add-dir", "/tmp", "hi"]).unwrap_err();
        assert_eq!(err.code, 2);
    }

    #[test]
    fn claude_rejects_both_resume_flags() {
        let err = parse(&["claude", "-r", "abc", "-c", "hi"]).unwrap_err();
        assert_eq!(err.code, 2);
    }

    #[test]
    fn gemini_keeps_both_resume_flags() {
        let inv = parse(&["gemini", "-r", "abc", "-c", "hi"]).unwrap();
        assert!(inv.continue_session);
        assert_eq!(inv.resume.as_deref(), Some("abc"));
    }

    #[test]
    fn tier_and_effort_are_positional_words() {
        let inv = parse(&["claude", "fast", "high", "ping"]).unwrap();
        assert_eq!(inv.tier, Some(Tier::Fast));
        assert_eq!(inv.effort.as_deref(), Some("high"));
        assert_eq!(inv.prompt.as_deref(), Some("ping"));

        let effort_only = parse(&["claude", "high", "ping"]).unwrap();
        assert_eq!(effort_only.tier, None);
        assert_eq!(effort_only.effort.as_deref(), Some("high"));

        let plain = parse(&["claude", "ping"]).unwrap();
        assert_eq!(plain.tier, None);
        assert_eq!(plain.effort, None);
        assert_eq!(plain.prompt.as_deref(), Some("ping"));

        // max is a tier and an effort. The tier slot wins when it stands alone.
        let max_tier = parse(&["claude", "max", "ping"]).unwrap();
        assert_eq!(max_tier.tier, Some(Tier::Max));
        assert_eq!(max_tier.effort, None);

        let max_effort = parse(&["grok", "fast", "max", "ping"]).unwrap();
        assert_eq!(max_effort.tier, Some(Tier::Fast));
        assert_eq!(max_effort.effort.as_deref(), Some("max"));

        // medium is a tier and an effort. Alone it is the tier, same model as the default.
        let medium_tier = parse(&["claude", "medium", "ping"]).unwrap();
        assert_eq!(medium_tier.tier, Some(Tier::Medium));
        assert_eq!(medium_tier.effort, None);

        let medium_effort = parse(&["claude", "fast", "medium", "ping"]).unwrap();
        assert_eq!(medium_effort.tier, Some(Tier::Fast));
        assert_eq!(medium_effort.effort.as_deref(), Some("medium"));

        let retired = parse(&["claude", "balanced", "ping"]).unwrap_err();
        assert_eq!(retired.code, 2);
        for word in Tier::all() {
            assert!(retired.message.contains(word.as_str()));
        }
        assert_eq!(parse(&["claude", "fast", "balanced"]).unwrap_err().code, 2);

        let stdin_mark = parse(&["claude", "fast", "-"]).unwrap();
        assert_eq!(stdin_mark.tier, Some(Tier::Fast));
        assert_eq!(stdin_mark.prompt.as_deref(), Some("-"));

        assert_eq!(
            parse(&["claude", "--tier", "fast", "ping"])
                .unwrap_err()
                .code,
            2
        );
        assert_eq!(
            parse(&["claude", "-e", "high", "ping"]).unwrap_err().code,
            2
        );
    }

    #[test]
    fn timeout_must_be_positive() {
        let err = parse(&["claude", "-t", "0", "hi"]).unwrap_err();
        assert_eq!(err.code, 2);
    }

    /// Help is the interface. A blank about or a blank option is a regression,
    /// including on commands added later.
    #[test]
    fn every_command_and_option_has_help() {
        fn assert_documented(cmd: &clap::Command) {
            let name = cmd.get_name().to_string();
            // clap's own `help` subcommand has an about and no long_about.
            let builtin_help = name == "help";
            let about = cmd.get_about().map(|s| s.to_string()).unwrap_or_default();
            assert!(!about.is_empty(), "{name} about");
            if !builtin_help {
                let long_about = cmd
                    .get_long_about()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                assert!(!long_about.is_empty(), "{name} long_about");
                let examples = cmd
                    .get_after_long_help()
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                assert!(!examples.is_empty(), "{name} examples");
            }
            for arg in cmd.get_arguments() {
                let id = arg.get_id().as_str();
                if id == "help" || id == "version" {
                    continue;
                }
                let help = arg.get_help().map(|s| s.to_string()).unwrap_or_default();
                assert!(!help.is_empty(), "{name} option {id}");
            }
            for sub in cmd.get_subcommands() {
                assert_documented(sub);
            }
        }

        assert_documented(&Cli::command());
    }

    #[test]
    fn after_flag_parses_before_or_after_provider() {
        let parsed = Cli::try_parse_from([
            "crew", "job", "run", "review", "--after", "impl", "grok", "-C", "repo", "check",
        ])
        .unwrap();
        let Some(Command::Job(job)) = parsed.command else {
            panic!("expected job");
        };
        let JobCommand::Run(run) = job.command else {
            panic!("expected job run");
        };
        let (after, trailing) = split_after_flag(run.after, &run.trailing).unwrap();
        assert_eq!(after.as_deref(), Some("impl"));
        assert_eq!(trailing, vec!["-C", "repo", "check"]);

        let (after2, trailing2) = split_after_flag(
            None,
            &[
                "-C".into(),
                "repo".into(),
                "--after".into(),
                "impl".into(),
                "check".into(),
            ],
        )
        .unwrap();
        assert_eq!(after2.as_deref(), Some("impl"));
        assert_eq!(trailing2, vec!["-C", "repo", "check"]);

        let (after3, trailing3) =
            split_after_flag(None, &["--after=impl".into(), "check".into()]).unwrap();
        assert_eq!(after3.as_deref(), Some("impl"));
        assert_eq!(trailing3, vec!["check"]);

        // `--` stops flag extraction so `--after` as a prompt is kept verbatim.
        let (after4, trailing4) = split_after_flag(None, &["--".into(), "--after".into()]).unwrap();
        assert_eq!(after4, None);
        assert_eq!(trailing4, vec!["--", "--after"]);

        assert_eq!(
            split_after_flag(Some("a".into()), &["--after".into(), "b".into()])
                .unwrap_err()
                .code,
            2
        );
        assert_eq!(
            split_after_flag(None, &["--after".into()])
                .unwrap_err()
                .code,
            2
        );
    }
}
