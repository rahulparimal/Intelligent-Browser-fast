//! `intelli-rust`: search your documents and manage the index, from a single small binary.

mod browse;
mod commands;
mod model;
mod private;
mod provider;

use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "intelli-rust", version, about = "Local search, admin UI and browser agent in one small binary")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Open the search home page (the default when no command is given)
    Ui(commands::UiArgs),
    /// Open the search settings and admin page
    Admin(commands::UiArgs),
    /// Add files or folders to the search index (txt, md, html, pdf, docx)
    Index(commands::IndexArgs),
    /// Restrict documents to certain users or groups (list, set, clear)
    Acl(commands::AclArgs),
    /// Say which documents a hosted model may see (everything else is confidential)
    Label(commands::LabelArgs),
    /// Private data (passwords, cards, addresses) the browser agent can type by name, kept encrypted
    Private(private::PrivateArgs),
    /// Search your documents from the terminal
    Search(commands::SearchArgs),
    /// Score search quality on a file of judged queries (keyword, fuzzy, dense, hybrid)
    Eval(commands::EvalArgs),
    /// Do a task in a real browser from plain English
    Run(browse::RunArgs),
    /// Show what the model would see for a page, and how many tokens that is
    Distill(browse::DistillArgs),
    /// The small local model: status, install (asks first), remove, serve
    Model(model::ModelArgs),
    /// Check the installation
    Doctor,
}

fn main() -> ExitCode {
    // Hidden worker commands: run before anything else (no async runtime, no threads) so the worker can restrict itself.
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd, file] if cmd == ibos_search::sandbox::WORKER_COMMAND => {
            return ExitCode::from(
                u8::try_from(ibos_search::sandbox::worker_main(std::path::Path::new(file))).unwrap_or(2),
            );
        }
        [cmd, file] if cmd == "__sandbox-selftest" => {
            let (applied, other_file_readable, tcp_allowed) =
                ibos_search::sandbox::self_test(std::path::Path::new(file));
            println!(
                "{}",
                serde_json::json!({"applied": applied, "other_file_readable": other_file_readable, "tcp_allowed": tcp_allowed})
            );
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("INTELLI_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    // A browsing run keeps the agent on the main thread and gives the browser connection one worker thread of its own, so a
    // question to the person (which blocks the main thread) never stops the browser's events. Other commands serve many requests.
    let browsing = matches!(cli.command, Some(Command::Run(_) | Command::Distill(_)));
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if browsing {
        builder.worker_threads(1);
    }
    let rt = match builder.enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: could not start the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = rt.block_on(async {
        match cli.command.unwrap_or(Command::Ui(commands::UiArgs::default())) {
            Command::Ui(a) => commands::ui(a, "/").await,
            Command::Admin(a) => commands::ui(a, "/admin").await,
            Command::Index(a) => commands::index(&a),
            Command::Acl(a) => commands::acl(&a),
            Command::Label(a) => commands::label(&a),
            Command::Private(a) => private::run(&a),
            Command::Search(a) => commands::search(&a),
            Command::Eval(a) => commands::eval(&a),
            Command::Run(a) => browse::run(a).await,
            Command::Distill(a) => browse::distill_cmd(a).await,
            Command::Model(a) => model::run(a).await,
            Command::Doctor => commands::doctor(),
        }
    });
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}
