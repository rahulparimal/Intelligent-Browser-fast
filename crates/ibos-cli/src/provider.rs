//! Choosing a model provider from `--model provider:name`, `--base-url` and the environment.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use ibos_llm::{Anthropic, Llm, OpenAiCompat};

pub(crate) struct Resolved {
    pub llm: Arc<dyn Llm>,
    pub model: String,
    pub provider: &'static str,
}

impl std::fmt::Debug for Resolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolved").field("provider", &self.provider).field("model", &self.model).finish_non_exhaustive()
    }
}

const TIMEOUT: Duration = Duration::from_mins(2);

fn nonempty(env: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env(key).filter(|v| !v.trim().is_empty())
}

/// A confidential task may use only a model on this machine: `local`, or `ollama` / `compat` pointing at a loopback address.
/// A hosted provider, or a remote `--base-url`, is refused rather than quietly used.
pub(crate) fn confidential_allows(spec: Option<&str>, base_url: Option<&str>) -> Result<()> {
    let provider = spec.map_or("local", |s| s.split_once(':').map_or(s, |(p, _)| p));
    // Ollama runs a model whose name ends in `-cloud` (or `:cloud`) on its own servers, whatever the address in front of it says
    let model = spec.and_then(|s| s.split_once(':')).map_or("", |(_, m)| m).to_ascii_lowercase();
    if matches!(provider, "ollama" | "compat" | "openai-compatible")
        && (model.ends_with("-cloud") || model.ends_with(":cloud"))
    {
        bail!(
            "--confidential: the model {model:?} runs on Ollama's servers, not on this computer. Use a model that is stored here; the task is not sent."
        );
    }
    let loopback = |default: Option<&str>| base_url.or(default).is_some_and(ibos_llm::net::is_loopback_url);
    let ok = match provider {
        "local" => base_url.is_none(),
        "ollama" => loopback(Some("http://localhost:11434/v1")),
        "compat" | "openai-compatible" => loopback(None),
        _ => false,
    };
    if ok {
        Ok(())
    } else {
        bail!(
            "--confidential: {provider} would send the task off this machine. Use --model local (install it with `intelli-rust model install`), or a server on localhost; the task is not sent to a hosted model."
        )
    }
}

/// `--route`: `auto` switches per-step model routing on, `off` keeps one model for the whole task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum RouteMode {
    Auto,
    Off,
}

/// Whether the task uses per-step model routing: `--model openai:auto`, or `--route auto` with the `openai` provider. Routing exists
/// only for the hosted `openai` provider and never for a confidential task; anything else that asks for it is an error, not a
/// quiet fall back to one model.
pub(crate) fn wants_routing(spec: Option<&str>, route: Option<RouteMode>, confidential: bool) -> Result<bool> {
    let (provider, name) = spec.map_or(("", ""), |s| s.split_once(':').unwrap_or((s, "")));
    // `auto` is a name with a meaning for the hosted OpenAI provider only; on another server it is a model like any other (C161)
    let auto_name = name == "auto" && provider == "openai";
    let asked = auto_name || route == Some(RouteMode::Auto);
    if !asked {
        return Ok(false);
    }
    if confidential {
        bail!(
            "--confidential: model routing sends the task to hosted OpenAI models, so it is not used for a confidential task. Use --model local."
        );
    }
    if provider != "openai" {
        bail!("model routing is only for the hosted OpenAI provider: use --model openai:auto");
    }
    if route == Some(RouteMode::Off) || (!name.is_empty() && !auto_name) {
        bail!("--model openai:{name} names one model, which cannot be combined with routing; use --model openai:auto");
    }
    Ok(true)
}

/// The routing table: the defaults, then the JSON file (`INTELLI_ROUTE_FILE`, else `routing.json` in the config directory if it
/// exists), then the `INTELLI_ROUTE_*` variables.
pub(crate) fn routing_table(
    env: &dyn Fn(&str) -> Option<String>,
    config_dir: &std::path::Path,
) -> Result<ibos_llm::route::RoutingTable> {
    let mut t = ibos_llm::route::RoutingTable::default();
    let file = match nonempty(env, "INTELLI_ROUTE_FILE") {
        Some(p) => Some(std::path::PathBuf::from(p)),
        None => Some(config_dir.join("routing.json")).filter(|p| p.exists()),
    };
    if let Some(p) = file {
        let text = std::fs::read_to_string(&p).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?;
        t = t.from_json(&text).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?;
    }
    t.from_env(env).map_err(|e| anyhow::anyhow!(e))
}

/// `spec` is `provider`, `provider:model` or nothing (auto-detect from API keys). `env` looks up environment variables, so the
/// logic is testable without touching the real environment.
pub(crate) fn resolve(
    spec: Option<&str>,
    base_url: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Resolved> {
    let (provider, name) = spec.map_or(("", ""), |s| s.split_once(':').unwrap_or((s, "")));
    let provider = if provider.is_empty() {
        if nonempty(env, "ANTHROPIC_API_KEY").is_some() {
            "anthropic"
        } else if nonempty(env, "OPENAI_API_KEY").is_some() {
            "openai"
        } else {
            bail!(
                "No LLM configured: set ANTHROPIC_API_KEY or OPENAI_API_KEY, or pass --model ollama:<model> (or --base-url for another OpenAI-compatible server)."
            );
        }
    } else {
        provider
    };
    let pick = |default: &str| if name.is_empty() { default.to_owned() } else { name.to_owned() };
    match provider {
        "anthropic" => {
            let Some(key) = nonempty(env, "ANTHROPIC_API_KEY") else { bail!("ANTHROPIC_API_KEY is not set") };
            let client = match base_url {
                Some(u) => Anthropic::with_base_url(u, &key, TIMEOUT)?,
                None => Anthropic::new(&key, TIMEOUT)?,
            };
            Ok(Resolved { llm: Arc::new(client), model: pick("claude-sonnet-5-5"), provider: "anthropic" })
        }
        "openai" => {
            let Some(key) = nonempty(env, "OPENAI_API_KEY") else { bail!("OPENAI_API_KEY is not set") };
            let base = base_url
                .map(str::to_owned)
                .or_else(|| nonempty(env, "OPENAI_BASE_URL"))
                .unwrap_or_else(|| "https://api.openai.com/v1".into());
            Ok(Resolved {
                llm: Arc::new(OpenAiCompat::new(&base, Some(key), TIMEOUT)?),
                model: pick("gpt-4o"),
                provider: "openai",
            })
        }
        "ollama" => {
            let base = base_url.unwrap_or("http://localhost:11434/v1");
            Ok(Resolved {
                llm: Arc::new(OpenAiCompat::new(base, None, TIMEOUT)?),
                model: pick("llama3.1"),
                provider: "ollama",
            })
        }
        "compat" | "openai-compatible" => {
            let Some(base) = base_url else { bail!("--base-url is required for an OpenAI-compatible server") };
            if name.is_empty() {
                bail!("give the model name: --model compat:<model>");
            }
            Ok(Resolved {
                llm: Arc::new(OpenAiCompat::new(base, nonempty(env, "OPENAI_API_KEY"), TIMEOUT)?),
                model: name.to_owned(),
                provider: "compat",
            })
        }
        other => {
            bail!("Unknown provider {other:?}; use anthropic, openai, ollama or compat (Google is not supported yet)")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn env<'a>(pairs: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn auto_detects_from_keys_with_anthropic_first() {
        let r = resolve(None, None, &env(&[("OPENAI_API_KEY", "sk-1")])).unwrap();
        assert_eq!((r.provider, r.model.as_str()), ("openai", "gpt-4o"));
        let r = resolve(None, None, &env(&[("OPENAI_API_KEY", "sk-1"), ("ANTHROPIC_API_KEY", "sk-ant")])).unwrap();
        assert_eq!(r.provider, "anthropic");
        let e = resolve(None, None, &env(&[("OPENAI_API_KEY", "  ")])).unwrap_err().to_string();
        assert!(e.contains("No LLM configured") && e.contains("ollama"), "{e}");
    }

    #[test]
    fn explicit_providers_and_models() {
        let k = env(&[("OPENAI_API_KEY", "sk-1"), ("ANTHROPIC_API_KEY", "sk-ant")]);
        assert_eq!(resolve(Some("openai:gpt-4o-mini"), None, &k).unwrap().model, "gpt-4o-mini");
        assert_eq!(resolve(Some("anthropic"), None, &k).unwrap().model, "claude-sonnet-5-5");
        let o = resolve(Some("ollama:qwen2.5"), None, &env(&[])).unwrap();
        assert_eq!((o.provider, o.model.as_str()), ("ollama", "qwen2.5"));
        assert_eq!(
            resolve(Some("ollama"), None, &env(&[])).unwrap().model,
            "llama3.1",
            "no key needed for a local model"
        );
        let c = resolve(Some("compat:my-model"), Some("http://127.0.0.1:1/v1"), &env(&[])).unwrap();
        assert_eq!((c.provider, c.model.as_str()), ("compat", "my-model"));
    }

    #[test]
    fn confidential_tasks_only_use_models_on_this_machine() {
        for (spec, base) in [
            (None, None),
            (Some("local"), None),
            (Some("ollama:qwen"), None),
            (Some("ollama"), Some("http://127.0.0.1:11434/v1")),
            (Some("compat:m"), Some("http://localhost:8080/v1")),
        ] {
            assert!(confidential_allows(spec, base).is_ok(), "{spec:?} {base:?}");
        }
        for (spec, base) in [
            (Some("anthropic"), None),
            (Some("openai:gpt-4o"), None),
            (Some("openai"), Some("http://127.0.0.1:1/v1")),
            (Some("ollama"), Some("http://gpu-box.lan:11434/v1")),
            (Some("compat:m"), None),
            (Some("compat:m"), Some("https://api.example.com/v1")),
            (Some("local"), Some("https://evil.example/v1")),
            (Some("nope"), None),
            (Some("ollama:gpt-oss:120b-cloud"), None),
            (Some("ollama:qwen3-coder:480b-cloud"), None),
            (Some("ollama:gpt-oss:cloud"), None),
            (Some("compat:Kimi-K2:1T-CLOUD"), Some("http://127.0.0.1:11434/v1")),
        ] {
            assert!(confidential_allows(spec, base).is_err(), "{spec:?} {base:?}");
        }
    }

    #[test]
    fn routing_is_only_for_openai_auto_and_never_for_confidential_tasks() {
        use RouteMode::{Auto, Off};
        assert!(wants_routing(Some("openai:auto"), None, false).unwrap());
        assert!(wants_routing(Some("openai"), Some(Auto), false).unwrap());
        assert!(wants_routing(Some("openai:auto"), Some(Auto), false).unwrap());
        for (spec, route) in [
            (None, None),
            (Some("openai"), None),
            (Some("openai:gpt-4o"), Some(Off)),
            (Some("anthropic"), None),
            (Some("openai"), Some(Off)),
            // C161: `auto` is a routing word for the hosted OpenAI provider only; a gateway may offer a model of that name
            (Some("compat:auto"), None),
            (Some("ollama:auto"), None),
            (Some("anthropic:auto"), None),
        ] {
            assert!(!wants_routing(spec, route, false).unwrap(), "{spec:?} {route:?}");
        }
        for (spec, route) in [
            (Some("anthropic"), Some(Auto)),
            (Some("ollama:auto"), Some(Auto)),
            (None, Some(Auto)),
            (Some("openai:gpt-4o"), Some(Auto)),
            (Some("openai:auto"), Some(Off)),
        ] {
            assert!(wants_routing(spec, route, false).is_err(), "{spec:?} {route:?}");
        }
    }

    /// `--confidential` with `openai:auto` is refused twice over: by the rule that a confidential task uses only a model on this
    /// machine, and by the routing rule. Either alone is enough.
    #[test]
    fn confidential_with_openai_auto_is_refused() {
        for route in [None, Some(RouteMode::Auto)] {
            for spec in [Some("openai:auto"), Some("openai"), None] {
                if route.is_none() && spec != Some("openai:auto") {
                    continue;
                }
                assert!(wants_routing(spec, route, true).is_err(), "{spec:?} {route:?}");
            }
        }
        let e = confidential_allows(Some("openai:auto"), None).unwrap_err().to_string();
        assert!(e.contains("would send the task off this machine"), "{e}");
        assert!(confidential_allows(Some("openai:auto"), Some("http://127.0.0.1:1/v1")).is_err());
    }

    #[test]
    fn the_routing_table_reads_defaults_then_file_then_environment() {
        let dir = tempfile::tempdir().unwrap();
        let none = env(&[]);
        assert_eq!(routing_table(&none, dir.path()).unwrap(), ibos_llm::route::RoutingTable::default());
        std::fs::write(dir.path().join("routing.json"), r#"{"default": "from-file:medium", "vision": "v-file"}"#)
            .unwrap();
        let t = routing_table(&env(&[("INTELLI_ROUTE_VISION", "v-env:high")]), dir.path()).unwrap();
        assert_eq!((t.default.model.as_str(), t.vision.model.as_str()), ("from-file", "v-env"));
        std::fs::write(dir.path().join("routing.json"), "{").unwrap();
        assert!(routing_table(&none, dir.path()).unwrap_err().to_string().contains("routing.json"));
        let other = dir.path().join("other.json");
        std::fs::write(&other, r#"{"escalated": "x:high"}"#).unwrap();
        let t = routing_table(&env(&[("INTELLI_ROUTE_FILE", other.to_str().unwrap())]), dir.path()).unwrap();
        assert_eq!(t.escalated.model, "x");
    }

    #[test]
    fn mistakes_get_actionable_errors() {
        let none = env(&[]);
        for (spec, base, needle) in [
            (Some("openai"), None, "OPENAI_API_KEY"),
            (Some("anthropic"), None, "ANTHROPIC_API_KEY"),
            (Some("google"), None, "Google"),
            (Some("nope:x"), None, "Unknown provider"),
            (Some("compat:m"), None, "--base-url"),
            (Some("compat"), Some("http://x/v1"), "model name"),
        ] {
            let e = resolve(spec, base, &none).unwrap_err().to_string();
            assert!(e.contains(needle), "{spec:?} -> {e}");
        }
    }
}
