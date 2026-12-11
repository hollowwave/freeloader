//! Command-line interface: argument parsing and presentation only.
//! All real work lives in the other modules.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::checkpoint;
use crate::db::Database;
use crate::error::{Error, IoContext, Result};
use crate::git;
use crate::gitignore::{GitignoreOutcome, PATTERN};
use crate::init::{init_project, InitReport, Step};
use crate::project::{find_root, ProjectPaths, CONFIG_FILE, DB_FILE, STATE_DIR};
use crate::render;
use crate::resume;
use crate::state::{self, EntryKind, ItemKind, ProjectStatus, Source, Status};

#[derive(Debug, Parser)]
#[command(
    name = "freeloader",
    version,
    about = "Local-first development companion: keep your progress safe when an AI chat session runs out.",
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Set up FREELOADER in the current directory (safe to run again)
    Init,
    /// Show the current task, subtasks, decisions, issues and what needs your review
    Status,
    /// Create, list, select and update tasks
    Task(TaskArgs),
    /// Add and update subtasks of the current task
    Subtask(SubtaskArgs),
    /// Record an accepted architectural decision
    Decision(RecordArgs),
    /// Record a known issue
    Issue(RecordArgs),
    /// Record an approach that was tried and failed
    Failed(RecordArgs),
    /// Set the next recommended action for the current task
    Next(RecordArgs),
    /// Mark an issue as resolved
    Resolve {
        /// Issue id (shown by `freeloader status`)
        id: i64,
    },
    /// Confirm an AI-suggested item after you have reviewed it
    Confirm {
        /// What kind of item to confirm
        #[arg(value_enum)]
        kind: ConfirmKind,
        /// Item id (shown by `freeloader status` or `freeloader task list`)
        id: i64,
    },
    /// Save, list, inspect or restore checkpoints (no subcommand saves one)
    Checkpoint(CheckpointArgs),
    /// Generate a continuation prompt to paste into an AI chat (prints it, or saves it with --out)
    Resume(ResumeArgs),
}

#[derive(Debug, Args)]
pub struct ResumeArgs {
    /// Save the prompt to this NEW file instead of printing it (an existing file is never overwritten)
    #[arg(short, long, value_name = "FILE")]
    pub out: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct TaskArgs {
    #[command(subcommand)]
    pub action: TaskAction,
}

#[derive(Debug, Subcommand)]
pub enum TaskAction {
    /// Create a task (it becomes the current task if there is none yet)
    New {
        /// Short one-line title
        title: String,
        /// Optional longer description
        #[arg(short, long)]
        description: Option<String>,
        /// This task came from an AI suggestion: record it as unconfirmed
        #[arg(long)]
        ai: bool,
    },
    /// List all tasks
    List,
    /// Make a task the current one
    Use {
        /// Task id
        id: i64,
    },
    /// Change a task's status
    Set {
        /// Task id
        id: i64,
        /// New status
        #[arg(value_enum)]
        status: StatusArg,
    },
}

#[derive(Debug, Args)]
pub struct SubtaskArgs {
    #[command(subcommand)]
    pub action: SubtaskAction,
}

#[derive(Debug, Subcommand)]
pub enum SubtaskAction {
    /// Add a subtask to the current task
    Add {
        /// Short one-line title
        title: String,
        /// This subtask came from an AI suggestion: record it as unconfirmed
        #[arg(long)]
        ai: bool,
    },
    /// Change a subtask's status
    Set {
        /// Subtask id
        id: i64,
        /// New status
        #[arg(value_enum)]
        status: StatusArg,
    },
}

/// Text to record, plus whether an AI suggested it.
#[derive(Debug, Args)]
pub struct RecordArgs {
    /// What to record (put it in quotes)
    pub text: String,
    /// An AI suggested this: record it as unconfirmed
    #[arg(long)]
    pub ai: bool,
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct CheckpointArgs {
    #[command(subcommand)]
    pub action: Option<CheckpointAction>,
    /// Optional note describing this checkpoint
    #[arg(short, long)]
    pub message: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum CheckpointAction {
    /// Save a checkpoint (same as running `freeloader checkpoint` alone)
    Save {
        /// Optional note describing this checkpoint
        #[arg(short, long)]
        message: Option<String>,
    },
    /// List saved checkpoints, newest first
    List,
    /// Show a saved checkpoint without changing anything
    Show {
        /// Checkpoint id
        id: i64,
    },
    /// Restore a checkpoint (your current state is saved first, so nothing is lost)
    Restore {
        /// Checkpoint id
        id: i64,
    },
}

/// Statuses accepted on the command line.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum StatusArg {
    /// Not started
    Todo,
    /// Being worked on
    InProgress,
    /// Waiting on something
    Blocked,
    /// An AI says it is finished: recorded as UNVERIFIED, not as completion
    ClaimedDone,
    /// You have verified that it is finished
    Done,
    /// No longer relevant
    Abandoned,
}

impl From<StatusArg> for Status {
    fn from(arg: StatusArg) -> Status {
        match arg {
            StatusArg::Todo => Status::Todo,
            StatusArg::InProgress => Status::InProgress,
            StatusArg::Blocked => Status::Blocked,
            StatusArg::ClaimedDone => Status::ClaimedDone,
            StatusArg::Done => Status::Done,
            StatusArg::Abandoned => Status::Abandoned,
        }
    }
}

/// Kinds of item that `confirm` accepts.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ConfirmKind {
    Task,
    Subtask,
    Decision,
    Issue,
    Failed,
    Next,
}

impl From<ConfirmKind> for ItemKind {
    fn from(kind: ConfirmKind) -> ItemKind {
        match kind {
            ConfirmKind::Task => ItemKind::Task,
            ConfirmKind::Subtask => ItemKind::Subtask,
            ConfirmKind::Decision => ItemKind::Decision,
            ConfirmKind::Issue => ItemKind::Issue,
            ConfirmKind::Failed => ItemKind::FailedApproach,
            ConfirmKind::Next => ItemKind::NextAction,
        }
    }
}

/// Find the project (current directory or a parent) and open its database.
fn open_project() -> Result<(PathBuf, Database)> {
    let cwd = std::env::current_dir().io_ctx("could not determine the current directory")?;
    let root = find_root(&cwd).ok_or(Error::NotInitialized)?;
    let db = Database::open_existing(&ProjectPaths::new(&root).db_file)?;
    Ok((root, db))
}

/// Execute a parsed command line.
pub fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Init => {
            let cwd = std::env::current_dir()
                .io_ctx("could not determine the current directory")?;
            let report = init_project(&cwd)?;
            println!("{}", render_init_report(&report));
            Ok(())
        }
        Command::Status => cmd_status(),
        Command::Task(args) => cmd_task(args.action),
        Command::Subtask(args) => cmd_subtask(args.action),
        Command::Decision(args) => cmd_record(EntryKind::Decision, args),
        Command::Issue(args) => cmd_record(EntryKind::Issue, args),
        Command::Failed(args) => cmd_record(EntryKind::FailedApproach, args),
        Command::Next(args) => cmd_record(EntryKind::NextAction, args),
        Command::Resolve { id } => {
            let (_root, mut db) = open_project()?;
            let entry = state::resolve_issue(db.connection_mut(), id)?;
            println!("Issue #{} marked as resolved.", entry.id);
            Ok(())
        }
        Command::Confirm { kind, id } => {
            let (_root, mut db) = open_project()?;
            let done = state::confirm(db.connection_mut(), kind.into(), id)?;
            let name = done.kind.command_name();
            if done.already_confirmed {
                println!("{} #{} was already confirmed: {}", name, done.id, done.text);
            } else {
                println!("Confirmed {} #{}: {}", name, done.id, done.text);
            }
            Ok(())
        }
        Command::Checkpoint(args) => cmd_checkpoint(args),
        Command::Resume(args) => cmd_resume(args),
    }
}

/// Print the continuation prompt (nothing else goes to stdout), or export it to a new file.
fn cmd_resume(args: ResumeArgs) -> Result<()> {
    let (root, db) = open_project()?;
    let input = resume::gather(db.connection(), &root)?;
    let prompt = resume::build_prompt(&input);
    if input.is_blank() {
        eprintln!(
            "note: nothing is recorded yet, so this prompt is mostly empty. \
             Add a task first with `freeloader task new \"...\"`."
        );
    }
    match args.out {
        None => {
            print!("{}", prompt);
            Ok(())
        }
        Some(path) => {
            resume::export_prompt(&path, &prompt)?;
            println!(
                "Wrote the resume prompt to {} ({} bytes).",
                path.display(),
                prompt.len()
            );
            println!(
                "It is plain text: paste it into any AI chat. Review it first, because it contains everything you recorded."
            );
            Ok(())
        }
    }
}

fn cmd_status() -> Result<()> {
    let (root, db) = open_project()?;
    let state = state::load_state(db.connection())?;
    let status = ProjectStatus::from_state(&state);
    let last = checkpoint::latest(db.connection())?;
    let git = git::gather(&root);
    println!("{}", render::render_status(&root, &status, last.as_ref(), &git));
    Ok(())
}

fn announce_status(kind: &str, id: i64, status: Status) {
    println!("Marked {} #{} as: {}.", kind, id, status.label());
    if status == Status::ClaimedDone {
        println!(
            "This is recorded as an unverified claim, not completion. Check the work, then run `freeloader {} set {} done`.",
            kind, id
        );
    }
}

fn cmd_task(action: TaskAction) -> Result<()> {
    let (_root, mut db) = open_project()?;
    match action {
        TaskAction::New {
            title,
            description,
            ai,
        } => {
            let task = state::create_task(
                db.connection_mut(),
                &title,
                description.as_deref().unwrap_or(""),
                Source::from_ai_flag(ai),
            )?;
            let note = if task.is_current {
                " (now the current task)"
            } else {
                ""
            };
            println!("Created task #{}: {}{}", task.id, task.title, note);
            if ai {
                println!(
                    "It is marked as an AI suggestion (unconfirmed). Review it, then run `freeloader confirm task {}`.",
                    task.id
                );
            }
        }
        TaskAction::List => {
            let tasks = state::list_tasks(db.connection())?;
            println!("{}", render::render_task_list(&tasks));
        }
        TaskAction::Use { id } => {
            let task = state::set_current_task(db.connection_mut(), id)?;
            println!("Current task is now #{}: {}", task.id, task.title);
        }
        TaskAction::Set { id, status } => {
            let change = state::set_task_status(db.connection_mut(), id, status.into())?;
            announce_status("task", change.task.id, change.task.status);
            if change.task.status == Status::Done && change.open_subtasks > 0 {
                println!(
                    "warning: {} subtask(s) of this task are not done yet.",
                    change.open_subtasks
                );
            }
        }
    }
    Ok(())
}

fn cmd_subtask(action: SubtaskAction) -> Result<()> {
    let (_root, mut db) = open_project()?;
    match action {
        SubtaskAction::Add { title, ai } => {
            let subtask =
                state::add_subtask(db.connection_mut(), &title, Source::from_ai_flag(ai))?;
            println!(
                "Added subtask #{} to task #{}: {}",
                subtask.id, subtask.task_id, subtask.title
            );
            if ai {
                println!(
                    "It is marked as an AI suggestion (unconfirmed). Review it, then run `freeloader confirm subtask {}`.",
                    subtask.id
                );
            }
        }
        SubtaskAction::Set { id, status } => {
            let subtask = state::set_subtask_status(db.connection_mut(), id, status.into())?;
            announce_status("subtask", subtask.id, subtask.status);
        }
    }
    Ok(())
}

fn cmd_record(kind: EntryKind, args: RecordArgs) -> Result<()> {
    let (_root, mut db) = open_project()?;
    let entry = state::add_entry(
        db.connection_mut(),
        kind,
        &args.text,
        Source::from_ai_flag(args.ai),
    )?;
    println!("Recorded {} #{}.", kind.label(), entry.id);
    if args.ai {
        println!(
            "It is marked as an AI suggestion (unconfirmed). Review it, then run `freeloader confirm {} {}`.",
            ItemKind::from(kind).command_name(),
            entry.id
        );
    }
    Ok(())
}

fn save_checkpoint(db: &mut Database, message: &str) -> Result<()> {
    let info = checkpoint::save(db.connection_mut(), message)?;
    println!("Saved checkpoint #{} ({}).", info.id, info.created_at);
    Ok(())
}

fn cmd_checkpoint(args: CheckpointArgs) -> Result<()> {
    let (_root, mut db) = open_project()?;
    match args.action {
        None => save_checkpoint(&mut db, args.message.as_deref().unwrap_or("")),
        Some(CheckpointAction::Save { message }) => {
            save_checkpoint(&mut db, message.as_deref().unwrap_or(""))
        }
        Some(CheckpointAction::List) => {
            let items = checkpoint::list(db.connection())?;
            println!("{}", render::render_checkpoint_list(&items));
            Ok(())
        }
        Some(CheckpointAction::Show { id }) => {
            let (info, snapshot) = checkpoint::load(db.connection(), id)?;
            println!("{}", render::render_checkpoint_detail(&info, &snapshot));
            Ok(())
        }
        Some(CheckpointAction::Restore { id }) => {
            let outcome = checkpoint::restore(db.connection_mut(), id)?;
            println!("Restored checkpoint #{}.", outcome.restored_from);
            println!(
                "Your previous state was saved first as checkpoint #{}; the restore itself is checkpoint #{}.",
                outcome.backup_id, outcome.new_id
            );
            println!("Nothing was deleted. You can go back with `freeloader checkpoint restore {}`.", outcome.backup_id);
            Ok(())
        }
    }
}

fn step_text(step: Step, created: &'static str, existing: &'static str) -> &'static str {
    match step {
        Step::Created => created,
        Step::Existing => existing,
    }
}

fn gitignore_text(outcome: GitignoreOutcome) -> String {
    match outcome {
        GitignoreOutcome::Created => format!("created, ignoring {}", PATTERN),
        GitignoreOutcome::Appended => format!("added {} (existing lines untouched)", PATTERN),
        GitignoreOutcome::AlreadyCovered => format!("already ignores {}; unchanged", PATTERN),
        GitignoreOutcome::SkippedNotUtf8 => "NOT modified (not a UTF-8 text file)".to_string(),
    }
}

/// Human-readable summary of what `init` did.
pub fn render_init_report(report: &InitReport) -> String {
    let mut lines: Vec<String> = Vec::new();
    if report.already_initialized() {
        lines.push(format!(
            "FREELOADER is already initialized in {}",
            report.root.display()
        ));
        lines.push("Nothing was overwritten.".to_string());
    } else {
        lines.push(format!("Initialized FREELOADER in {}", report.root.display()));
    }
    lines.push(String::new());

    let kinds = if report.ecosystems.is_empty() {
        "no known project type detected".to_string()
    } else {
        report.ecosystems.join(", ")
    };
    lines.push(format!("  project     {} ({})", report.project_name, kinds));
    lines.push(format!(
        "  state dir   {}/  [{}]",
        STATE_DIR,
        step_text(report.state_dir, "created", "already existed")
    ));
    lines.push(format!(
        "  config      {}/{}  [{}]",
        STATE_DIR,
        CONFIG_FILE,
        step_text(report.config, "created", "kept unchanged")
    ));
    lines.push(format!(
        "  database    {}/{}  [{}, schema v{}]",
        STATE_DIR,
        DB_FILE,
        step_text(report.database, "created", "kept"),
        report.schema_version
    ));
    lines.push(format!("  .gitignore  {}", gitignore_text(report.gitignore)));

    if report.gitignore == GitignoreOutcome::SkippedNotUtf8 {
        lines.push(String::new());
        lines.push(format!(
            "warning: .gitignore is not UTF-8 text, so it was left untouched. \
             Add the line `{}` to it yourself so local state is not committed.",
            PATTERN
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use std::path::PathBuf;

    fn report() -> InitReport {
        InitReport {
            root: PathBuf::from("proj"),
            project_name: "demo".to_string(),
            ecosystems: vec!["git".to_string(), "rust".to_string()],
            state_dir: Step::Created,
            config: Step::Created,
            database: Step::Created,
            gitignore: GitignoreOutcome::Created,
            schema_version: 1,
        }
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn init_parses() {
        let cli = Cli::try_parse_from(["freeloader", "init"]).unwrap();
        assert!(matches!(cli.command, Command::Init));
    }

    #[test]
    fn unknown_commands_are_rejected() {
        assert!(Cli::try_parse_from(["freeloader", "explode"]).is_err());
    }

    #[test]
    fn fresh_init_report_mentions_what_was_created() {
        let text = render_init_report(&report());
        assert!(text.starts_with("Initialized FREELOADER in"));
        assert!(text.contains("demo (git, rust)"));
        assert!(text.contains("[created]"));
        assert!(text.contains("schema v1"));
    }

    #[test]
    fn repeat_init_report_says_nothing_was_overwritten() {
        let mut r = report();
        r.state_dir = Step::Existing;
        r.config = Step::Existing;
        r.database = Step::Existing;
        r.gitignore = GitignoreOutcome::AlreadyCovered;
        let text = render_init_report(&r);
        assert!(text.contains("already initialized"));
        assert!(text.contains("Nothing was overwritten."));
        assert!(text.contains("kept unchanged"));
    }

    #[test]
    fn skipped_gitignore_produces_a_warning() {
        let mut r = report();
        r.gitignore = GitignoreOutcome::SkippedNotUtf8;
        let text = render_init_report(&r);
        assert!(text.contains("warning:"));
        assert!(text.contains(".freeloader/"));
    }

    fn parse(args: &[&str]) -> std::result::Result<Cli, clap::Error> {
        let mut full = vec!["freeloader"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full)
    }

    #[test]
    fn task_new_parses_title_description_and_ai_flag() {
        let cli = parse(&["task", "new", "My task", "-d", "details", "--ai"]).unwrap();
        match cli.command {
            Command::Task(TaskArgs {
                action:
                    TaskAction::New {
                        title,
                        description,
                        ai,
                    },
            }) => {
                assert_eq!(title, "My task");
                assert_eq!(description.as_deref(), Some("details"));
                assert!(ai);
            }
            other => panic!("unexpected: {:?}", other),
        }
    }

    #[test]
    fn statuses_parse_and_unknown_ones_are_rejected() {
        for name in ["todo", "in-progress", "blocked", "claimed-done", "done", "abandoned"] {
            assert!(parse(&["task", "set", "1", name]).is_ok(), "{}", name);
            assert!(parse(&["subtask", "set", "1", name]).is_ok(), "{}", name);
        }
        assert!(parse(&["task", "set", "1", "finished"]).is_err());
        assert!(parse(&["task", "set", "abc", "done"]).is_err());
        assert!(parse(&["task", "set", "1"]).is_err());
    }

    #[test]
    fn record_commands_need_text_and_accept_the_ai_flag() {
        for name in ["decision", "issue", "failed", "next"] {
            assert!(parse(&[name]).is_err(), "{} without text", name);
            assert!(parse(&[name, "some text"]).is_ok());
            assert!(parse(&[name, "some text", "--ai"]).is_ok());
        }
    }

    #[test]
    fn confirm_and_resolve_parse() {
        for kind in ["task", "subtask", "decision", "issue", "failed", "next"] {
            assert!(parse(&["confirm", kind, "3"]).is_ok(), "{}", kind);
        }
        assert!(parse(&["confirm", "bogus", "3"]).is_err());
        assert!(parse(&["confirm", "task"]).is_err());
        assert!(parse(&["resolve", "4"]).is_ok());
        assert!(parse(&["resolve"]).is_err());
    }

    #[test]
    fn checkpoint_alone_saves_and_subcommands_parse() {
        let cli = parse(&["checkpoint"]).unwrap();
        assert!(matches!(&cli.command, Command::Checkpoint(a) if a.action.is_none()));

        let cli = parse(&["checkpoint", "-m", "before refactor"]).unwrap();
        match cli.command {
            Command::Checkpoint(a) => {
                assert!(a.action.is_none());
                assert_eq!(a.message.as_deref(), Some("before refactor"));
            }
            other => panic!("unexpected: {:?}", other),
        }

        assert!(parse(&["checkpoint", "save", "-m", "x"]).is_ok());
        assert!(parse(&["checkpoint", "list"]).is_ok());
        assert!(parse(&["checkpoint", "show", "2"]).is_ok());
        assert!(parse(&["checkpoint", "restore", "2"]).is_ok());
        assert!(parse(&["checkpoint", "restore"]).is_err());
        assert!(parse(&["checkpoint", "show", "two"]).is_err());
    }

    #[test]
    fn resume_parses_with_and_without_an_output_file() {
        match parse(&["resume"]).unwrap().command {
            Command::Resume(args) => assert!(args.out.is_none()),
            other => panic!("unexpected: {:?}", other),
        }
        for flag in ["--out", "-o"] {
            match parse(&["resume", flag, "prompt.txt"]).unwrap().command {
                Command::Resume(args) => {
                    assert_eq!(args.out, Some(std::path::PathBuf::from("prompt.txt")))
                }
                other => panic!("unexpected: {:?}", other),
            }
        }
        assert!(parse(&["resume", "--out"]).is_err(), "--out needs a file name");
        assert!(parse(&["resume", "extra"]).is_err());
    }

    #[test]
    fn status_and_subtask_commands_parse() {
        assert!(parse(&["status"]).is_ok());
        assert!(parse(&["subtask", "add", "write tests", "--ai"]).is_ok());
        assert!(parse(&["subtask", "add"]).is_err());
        assert!(parse(&["task"]).is_err());
    }

    #[test]
    fn projects_without_known_markers_are_described_plainly() {
        let mut r = report();
        r.ecosystems.clear();
        assert!(render_init_report(&r).contains("no known project type detected"));
    }
}
