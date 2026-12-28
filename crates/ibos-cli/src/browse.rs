//! `run` (the agent) and `distill` (what the model would see), the two commands that use a browser.

use std::io::{IsTerminal, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Args;
use ibos_agent::{Agent, AgentConfig, ConfirmMode, Guard, GuardConfig, RunReport, StopReason};
use ibos_cdp::{Browser, LaunchOptions};
use ibos_ctx::observe::render_full;
use ibos_ctx::{FittedTokenizer, Tokenizer};
use ibos_dom::{DistillOptions, distill};
use ibos_mem::StepArena;
use ibos_search::paths::config_dir;

use crate::provider::resolve;

#[derive(Debug, Args)]
#[allow(clippy::struct_excessive_bools)] // independent command-line switches
pub(crate) struct RunArgs {
    /// What to do, in plain English
    task: String,
    /// `provider[:model]` (anthropic, openai, ollama, compat). Default: from your API keys
    #[arg(long)]
    model: Option<String>,
    /// Endpoint for ollama / compat / openai-compatible servers
    #[arg(long)]
    base_url: Option<String>,
    /// Run without a visible browser window
    #[arg(long)]
    headless: bool,
    #[arg(long, default_value_t = 30)]
    max_steps: u32,
    /// Stop when the task has used this many tokens (prompt + completion)
    #[arg(long, default_value_t = 200_000)]
    budget: u64,
    /// Only browse these domains (repeatable; `*.example.com` allowed)
    #[arg(long = "allow-domain")]
    allow_domain: Vec<String>,
    /// Never browse these domains (repeatable)
    #[arg(long = "block-domain")]
    block_domain: Vec<String>,
    /// `risky`: ask before purchases, deletions and sends (denied when there is no terminal). `off`: never ask
    #[arg(long, value_enum, default_value_t = Confirm::Risky)]
    confirm: Confirm,
    /// Where to write the audit log (default: the config directory)
    #[arg(long)]
    audit_log: Option<PathBuf>,
    /// Start Chromium without its security sandbox (needed as root). Pages then run with your full rights: use only on trusted sites
    #[arg(long)]
    allow_no_sandbox: bool,
    /// Let the agent type your saved private data by name (it never sees the values); asks for your passphrase
    #[arg(long)]
    private: bool,
    /// `auto`: choose the OpenAI model and reasoning effort for each step (same as `--model openai:auto`). `off`: one model for the
    /// whole task (the default). Only for the hosted `openai` provider; never with `--confidential`
    #[arg(long, value_enum)]
    route: Option<crate::provider::RouteMode>,
    /// With model routing: use the planning route (`gpt-6.2-sol`, medium) for every step
    #[arg(long)]
    plan: bool,
    /// The task is confidential: only a model on this machine may see it (`--model local`, the default here, or a loopback server).
    /// Never falls back to a hosted model
    #[arg(long)]
    confidential: bool,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Confirm {
    Risky,
    Off,
}

#[derive(Debug, Args)]
#[allow(clippy::struct_excessive_bools)] // independent command-line switches
pub(crate) struct DistillArgs {
    /// A URL, or the path of an HTML file
    target: String,
    /// Include everything: elements below the viewport and every repeated item
    #[arg(long)]
    full: bool,
    /// Show the browser window
    #[arg(long)]
    headed: bool,
    /// Start Chromium without its security sandbox (needed as root). Pages then run with your full rights: use only on trusted sites
    #[arg(long)]
    allow_no_sandbox: bool,
    /// Print JSON instead of text
    #[arg(long)]
    json: bool,
}

fn tokenizer() -> Arc<dyn Tokenizer> {
    #[cfg(feature = "exact-tokens")]
    if let Ok(t) = ibos_ctx::tokens::OpenAiTokenizer::o200k() {
        return Arc::new(t);
    }
    Arc::new(FittedTokenizer)
}

fn ask_on_terminal(reason: &str) -> bool {
    if !std::io::stdin().is_terminal() {
        return false;
    }
    eprint!("\n[guardrail] The agent {reason}. Allow? [y/N] ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

fn default_audit_path() -> PathBuf {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    config_dir().join("audit").join(format!("{secs}.jsonl"))
}

pub(crate) async fn run(a: RunArgs) -> Result<ExitCode> {
    // kept alive for the whole run: the model server dies with it
    let mut local_server = None;
    let spec = a.model.as_deref();
    if a.confidential {
        crate::provider::confidential_allows(spec, a.base_url.as_deref())?;
        // a server on this computer that passes requests on (a gateway, a relay) would carry the task out: refuse the ones that say so
        let provider = spec.map_or("local", |s| s.split_once(':').map_or(s, |(p, _)| p));
        if matches!(provider, "ollama" | "compat" | "openai-compatible") {
            let base = a.base_url.as_deref().unwrap_or("http://localhost:11434/v1");
            ibos_llm::OpenAiCompat::new(base, None, std::time::Duration::from_secs(10))?
                .refuse_if_relay()
                .await
                .map_err(|e| anyhow::anyhow!("--confidential: {e}"))?;
            eprintln!(
                "confidential task: the program on {base} must keep the task on this computer; the program cannot check that (see the user guide, section 4)"
            );
        }
    }
    let routing = crate::provider::wants_routing(spec, a.route, a.confidential)?;
    if a.plan && !routing {
        anyhow::bail!("--plan needs model routing: use --model openai:auto");
    }
    let mut resolved = if spec == Some("local") || (a.confidential && spec.is_none()) {
        let server = crate::model::start_local().await?;
        let llm: Arc<dyn ibos_llm::Llm> = Arc::new(server.llm()?);
        local_server = Some(server);
        crate::provider::Resolved { llm, model: "local".into(), provider: "local" }
    } else {
        resolve(spec, a.base_url.as_deref(), &|k| std::env::var(k).ok())?
    };
    let table = if routing {
        for v in ibos_llm::route::unknown_route_vars(std::env::vars_os().filter_map(|(k, _)| k.into_string().ok())) {
            eprintln!(
                "warning: {v} is not a routing variable and is ignored (ESCALATED, PLANNING, VISION, MULTISTEP, DEFAULT)"
            );
        }
        let t = crate::provider::routing_table(&|k| std::env::var(k).ok(), &config_dir())?;
        // the default route's name stands for the task in the model profile and the start-up line
        resolved.model.clone_from(&t.default.model);
        Some(t)
    } else {
        None
    };
    if a.confidential {
        // the invariant lives in ibos-model: this task holds only the local model, so nothing it does can reach a hosted one
        let routed = ibos_model::Router::new(Some(resolved.llm.clone()), None)
            .for_task(ibos_search::sensitivity::Sensitivity::Confidential)?;
        resolved.llm = Arc::new(routed);
        eprintln!("confidential task: local model only");
    }
    let browser =
        Browser::launch(launch_options(a.headless, a.allow_no_sandbox)).await.context("could not start a browser")?;
    let page = browser.new_page().await?;
    let guard = Guard::new(
        GuardConfig {
            allowed_domains: a.allow_domain,
            blocked_domains: a.block_domain,
            confirm_mode: if matches!(a.confirm, Confirm::Off) { ConfirmMode::Off } else { ConfirmMode::Risky },
            audit_path: Some(a.audit_log.unwrap_or_else(default_audit_path)),
        },
        Box::new(ask_on_terminal),
    );
    let cfg = AgentConfig {
        model: resolved.model.clone(),
        routing: table
            .as_ref()
            .map(|t| ibos_agent::AgentRouting { plan_first: a.plan, ..ibos_agent::AgentRouting::new(t.clone()) }),
        max_steps: a.max_steps,
        token_budget: a.budget,
        tokenizer: Some(tokenizer()),
        // off until the compact page view has been compared with the old one on a real model
        compact_view: std::env::var("IBOS_COMPACT_VIEW").is_ok_and(|v| v == "1"),
        append_log: std::env::var("IBOS_APPEND_LOG").is_ok_and(|v| v == "1"),
        on_step: Some(Arc::new(|s| {
            eprintln!("step {}: {} -> {}", s.n, s.action, s.outcome.lines().next().unwrap_or(""));
        })),
        ..AgentConfig::default()
    }
    .with_profile(&ibos_llm::ModelProfile::for_model(
        if resolved.provider == "anthropic" { ibos_llm::Provider::Anthropic } else { ibos_llm::Provider::OpenAiCompat },
        &resolved.model,
    ));
    if let Some(t) = &table {
        eprintln!(
            "model: openai, routed per step (names are defaults you can override, not checked against OpenAI): {}",
            t.describe()
        );
    } else {
        eprintln!("model: {}:{}", resolved.provider, resolved.model);
    }
    if a.private && matches!(a.confirm, Confirm::Off) {
        eprintln!("warning: --confirm off also switches off the question before passwords and cards are typed.");
    }
    let mut agent = Agent::new(page, resolved.llm, cfg, guard);
    if a.private {
        agent = agent.with_vault(Arc::new(std::sync::Mutex::new(crate::private::open()?)));
    }
    let report = agent.run(&a.task).await;
    print_report(&report);
    browser.close().await;
    if let Some(mut s) = local_server {
        s.stop().await;
    }
    Ok(if report.success { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn print_report(r: &RunReport) {
    match &r.stop {
        StopReason::Done if r.success => println!("{}", r.answer),
        StopReason::Done => println!("(the agent reported it could not complete the task) {}", r.answer),
        StopReason::MaxSteps => println!("(stopped: step limit reached)"),
        StopReason::Budget => println!("(stopped: token budget reached)"),
        StopReason::TooManyInvalidReplies => {
            println!("(stopped: the model kept sending replies that are not valid actions)");
        }
        StopReason::ModelError(e) => println!("(stopped: the model call failed: {e})"),
        StopReason::BrowserError(e) => println!("(stopped: the browser failed: {e})"),
        StopReason::PrivateData(e) => println!("(stopped: the private data store changed during the run: {e})"),
    }
    let u = r.usage.total();
    eprintln!(
        "tokens: prompt={} (cached={}, {:.0}%) completion={} over {} calls; {} blocked by guardrails",
        u.prompt,
        u.cached_prompt,
        r.usage.cache_hit_rate() * 100.0,
        u.completion,
        r.usage.calls(),
        r.denied
    );
    if r.routes().iter().any(|(_, e, _)| e.is_some()) {
        for (model, effort, n) in r.routes() {
            let calls = r.usage.by_model().get(&model).map_or(0, |m| m.calls);
            eprintln!("route: {model} effort={} steps={n} (calls on this model: {calls})", effort.unwrap_or("-"));
        }
    }
}

fn target_url(target: &str) -> Result<String> {
    if target.contains("://") || target.starts_with("data:") || target == "about:blank" {
        return Ok(target.to_owned());
    }
    let abs =
        Path::new(target).canonicalize().with_context(|| format!("{target} is neither a URL nor an existing file"))?;
    // `Url::from_file_path` gets Windows drive letters and escaping right (`file:///C:/dir/page.html`)
    url::Url::from_file_path(&abs)
        .map(String::from)
        .map_err(|()| anyhow::anyhow!("{} cannot be turned into a file URL", abs.display()))
}

pub(crate) async fn distill_cmd(a: DistillArgs) -> Result<ExitCode> {
    let url = target_url(&a.target)?;
    let browser =
        Browser::launch(launch_options(!a.headed, a.allow_no_sandbox)).await.context("could not start a browser")?;
    let page = browser.new_page().await?;
    page.navigate(&url).await?;
    let obs = page.observe_raw().await?;
    let opts = if a.full {
        DistillOptions {
            keep_repeat: usize::MAX,
            include_offscreen: true,
            max_elements: usize::MAX,
            ..DistillOptions::default()
        }
    } else {
        DistillOptions::default()
    };
    let arena = StepArena::new();
    let t0 = std::time::Instant::now();
    let d = distill(
        &obs.url,
        &obs.title,
        obs.ax.get(),
        Some(obs.dom.get()),
        (obs.viewport.width, obs.viewport.height),
        &opts,
        &arena,
    )?;
    let took = t0.elapsed();
    let text = render_full(&d.snapshot);
    let tok = tokenizer();
    let tokens = tok.count(&text);
    if a.json {
        let elements: Vec<_> =
            d.snapshot.elems.iter().map(|(h, e)| serde_json::json!({"h": h, "role": e.role, "text": e.text})).collect();
        let out = serde_json::json!({"url": d.snapshot.url, "title": d.snapshot.title, "more_below": d.snapshot.more_below, "elements": elements,
            "stats": {"input_bytes": d.stats.input_bytes, "ax_nodes": d.stats.ax_nodes, "kept": d.stats.kept, "collapsed_items": d.stats.collapsed_items, "below_viewport": d.stats.below_viewport,
                      "chars": text.len(), "tokens": tokens, "tokenizer": tok.name(), "distill_micros": took.as_micros()}});
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("{text}");
        eprintln!(
            "raw: {} bytes from {} accessibility nodes -> distilled: {} chars, {tokens} tokens ({}), {} elements, {} collapsed, {} below the viewport; distilled in {took:?}",
            d.stats.input_bytes,
            d.stats.ax_nodes,
            text.len(),
            tok.name(),
            d.stats.kept,
            d.stats.collapsed_items,
            d.stats.below_viewport
        );
    }
    browser.close().await;
    Ok(ExitCode::SUCCESS)
}

/// Browser settings: the sandbox stays on unless asked off, by the flag or by `INTELLI_NO_SANDBOX=1`.
fn launch_options(headless: bool, allow_no_sandbox: bool) -> LaunchOptions {
    let defaults = LaunchOptions::default();
    LaunchOptions { headless, allow_no_sandbox: allow_no_sandbox || defaults.allow_no_sandbox, ..defaults }
}

#[cfg(test)]
mod tests {
    use super::target_url;

    #[test]
    fn urls_pass_through_and_files_become_file_urls() {
        assert_eq!(target_url("https://example.com/a?b=1").unwrap(), "https://example.com/a?b=1");
        assert_eq!(target_url("about:blank").unwrap(), "about:blank");
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("my page.html");
        std::fs::write(&f, "x").unwrap();
        let u = target_url(f.to_str().unwrap()).unwrap();
        assert!(u.starts_with("file:///") && u.ends_with("my%20page.html"), "{u}");
        assert!(target_url("/no/such/page.html").is_err());
    }
}
