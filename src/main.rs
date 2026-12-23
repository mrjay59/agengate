use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agentgate::api::api;
use agentgate::config::load_config;
use agentgate::service::ServiceRegistry;
use agentgate::types::{ChatCompletionRequest, ChatMessage, MessageRole};
use agentgate::provider::bridge::spike::{run_spike_bridge, SpikeConfig};
use agentgate::provider::bridge::shim::run_stdio_shim;
use anyhow::Result;
use axum::serve::Serve;
use clap::{Parser, Subcommand};
use tokio::signal;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
#[command(propagate_version = true)]
struct Args {
    #[command(subcommand)]
    command: Commands,

    /// Path to config.toml
    #[arg(long)]
    config: Option<PathBuf>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Start the API server
    Serve {
        /// Bind host (overrides [server] host)
        #[arg(long)]
        host: Option<String>,
        /// Bind port (overrides [server] port)
        #[arg(long)]
        port: Option<u16>,
    },
    /// Show available models from each provider
    Models {
        /// Only show models for this provider id
        #[arg(long)]
        provider: Option<String>,
    },
    /// Test a provider chat completion
    Test {
        /// Model id, e.g. opencode/9router/free-forever
        model: String,
        /// Prompt text
        prompt: String,
    },
    /// Initialize config (at --config path if given, else ~/.config/agentgate/agentgate.toml)
    Init {
        /// Overwrite existing config file
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Show AgentGate runtime context (host_os, workspace_root, cwd, node_id, mode, log_hint)
    Status,
    /// Stream recent agentgate logs (platform-aware: Windows err.log / Linux journalctl)
    Logs {
        /// Number of tail lines to print
        #[arg(long, default_value_t = 100)]
        tail: usize,
    },
    /// Diagnostics: provider/reasoning report, client matrix, synthetic probe
    Doctor {
        /// Serve timestamped synthetic reasoning streams (no model call)
        #[arg(long, default_value_t = false)]
        probe_reasoning: bool,
        /// Run full provider probe chain (D1-D4) per spec §16/§17
        #[arg(long, default_value_t = false)]
        probe_chain: bool,
        /// Print the embedded client/9router matrix and exit
        #[arg(long, default_value_t = false)]
        matrix: bool,
        /// Bind host for the probe server
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Bind port for the probe server
        #[arg(long, default_value_t = 8799)]
        port: u16,
        /// Stop the probe server after N seconds
        #[arg(long, default_value_t = 120)]
        seconds: u64,
        /// Keep the probe server running until Ctrl+C
        #[arg(long, default_value_t = false)]
        follow: bool,
    },
    /// Spike-bridge prototype test for CLI bridge providers (spec_tooling.md §17)
    SpikeBridge {
        /// CLI binary to drive (default opencode)
        #[arg(long, default_value = "opencode")] cli: String,
        /// Model id to test through the bridge
        #[arg(long)] model: String,
        /// Bridge listen port
        #[arg(long, default_value_t = 8799)] port: u16,
        /// Prompt to send (default empty)
        #[arg(long, default_value = "")] prompt: String,
        /// Keep-alive/timeout seconds
        #[arg(long, default_value_t = 600)] timeout: u64,
    },
    /// MCP stdio shim for CLI agents (bridge.transport = "stdio_shim")
    McpShim {
        /// Session ID
        #[arg(long)]
        session: String,
        /// Session token (Bearer)
        #[arg(long)]
        token: String,
        /// Bridge host
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Bridge port
        #[arg(long, default_value_t = 8799)]
        port: u16,
    },

    /// Pull and apply a binary update from master (manual/opt-in; no master-push).
    SelfUpdate {
        /// Master base URL (e.g. http://100.80.212.87:18790). Falls back to cluster.master_url from config.
        #[arg(long)]
        master: Option<String>,
        /// Version to install (e.g. 0.3.100).
        #[arg(long)]
        version: String,
        /// Admin token for master release endpoint (x-agentgate-admin-key / Bearer). Falls back to AGENTGATE_ADMIN_API_KEY env.
        #[arg(long)]
        token: Option<String>,
        /// Restart agentgate service after a successful update (best-effort).
        #[arg(long, default_value_t = true)]
        restart: bool,
    },

    /// Manage free models and their quota state
    #[command(subcommand)]
    Modelfree(ModelfreeCommand),
}

#[derive(Subcommand, Debug)]
pub enum ModelfreeCommand {
    /// Enable all quota-disabled free models
    Enable,
}

/// Whether the config opts Ollama into CLI bridge mode.
fn ollama_cli_enabled(config: &agentgate::config::Config) -> bool {
    config
        .provider
        .iter()
        .any(|p| p.id == "ollama" && p.ollama_mode.as_deref() == Some("cli"))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(
            |_| "agentgate=debug,axum=debug,tower_http=debug".into(),
        ))
        // FIX-MCP-STDOUT: never write logs / ANSI escapes to stdout. The
        // `mcp-shim` subcommand uses stdout as a JSON-RPC pipe; any log line
        // (or ESC sequence) there corrupts the MCP stream and makes opencode
        // close the connection, which surfaces as a stuck tool turn.
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(false),
        )
        .init();

    let args = Args::parse();

    // `init` must not require the target config to exist yet: with an explicit
    // --config pointing at a new file, the load below would fail before the
    // Init handler could write it. Bypass loading for Init only.
    let config = if matches!(args.command, Commands::Init { .. }) {
        agentgate::config::Config::default().apply_env_overrides()
    } else {
        match &args.config {
            Some(path) => {
                let content = tokio::fs::read_to_string(path).await?;
                toml::from_str::<agentgate::config::Config>(&content)?
            }
            None => load_config().await?,
        }.apply_env_overrides()
    };

    match &args.command {
        Commands::Serve { host, port } => {
            use tokio::net::TcpListener;
            // Augment PATH with common CLI install locations (nvm node versions,
            // npm global, homebrew, ...) so providers like opencode (often
            // installed via nvm) are discoverable even in non-interactive
            // sessions (systemd, tmux without profile sourcing).
            let sep = if cfg!(target_os = "windows") { ';' } else { ':' };
            let mut path = std::env::var("PATH").unwrap_or_default();
            let mut extra: Vec<String> = Vec::new();
            if let Ok(home) = std::env::var("HOME") {
                let nvm_root = format!("{}/.nvm/versions/node", home);
                if let Ok(entries) = std::fs::read_dir(&nvm_root) {
                    for e in entries.flatten() {
                        let bin = e.path().join("bin");
                        if bin.is_dir() {
                            extra.push(bin.to_string_lossy().to_string());
                        }
                    }
                }
                let npm_global = format!("{}/.npm-global/bin", home);
                if std::path::Path::new(&npm_global).is_dir() {
                    extra.push(npm_global);
                }
            }
            for d in ["/usr/local/bin", "/usr/bin", "/opt/homebrew/bin"] {
                if std::path::Path::new(d).is_dir() {
                    extra.push(d.to_string());
                }
            }
            if cfg!(target_os = "windows") {
                if let Ok(appdata) = std::env::var("APPDATA") {
                    let npm = format!("{}\\npm", appdata);
                    if std::path::Path::new(&npm).is_dir() {
                        extra.push(npm);
                    }
                }
            }
            for d in extra {
                if !path.split(sep).any(|p| p == d) {
                    path = format!("{}{}{}", d, sep, path);
                }
            }
            std::env::set_var("PATH", &path);
            tracing::info!(path = %path, "Augmented PATH for CLI discovery");
            let host = host.as_deref().unwrap_or(&config.server.host);
            let port = port.unwrap_or(config.server.port);
            let bind_addr = format!("{}:{}", host, port);
            std::env::set_var("AGENTGATE_BRIDGE_PORT", port.to_string());

            // FIX-KEYSTORE / FIX-QUOTA-ACCOUNTING: always open the store so
            // usage/accounting and admin key endpoints work. Enforcement only
            // activates when [server.auth] enabled = true (default false), so
            // legacy deployments with static `api_keys` are unaffected.
            let key_store = agentgate::keystore::KeyStore::open(
                config.auth.key_store_path.clone()
                    .unwrap_or_else(agentgate::keystore::default_key_store_path),
                config.quota.clone(),
                config.auth.enabled,
                config.auth.admin_keys.clone(),
            ).map_err(|e| anyhow::anyhow!(e.message()))?;
            agentgate::keystore::init_keystore(key_store);
            tracing::info!(auth_enabled = config.auth.enabled, "Key store initialised");

            let mut registry = ServiceRegistry::with_config(
                config.routing.clone(),
                config.bridge.clone(),
                config.reasoning.clone(),
                config.defaults.clone(),
                ollama_cli_enabled(&config),
                config.limits.clone(),
            )
            .with_request_timeout(std::time::Duration::from_secs(config.server.request_timeout_secs))
            .with_quota_config(&config.quota);
            // Ensure registry sees the real loaded config (not default).
            *registry.config.write().await = config.clone();
            registry.cluster.reconfigure(config.cluster.mode.clone(), config.cluster.node_id.clone(), config.cluster.master.sticky_session).await;
            registry.cluster.set_local_max_inflight(config.cluster.max_active_sessions);
            for n in &config.cluster.master.nodes {
                let _ = registry.cluster.upsert_node(agentgate::cluster::JoinRequest {
                    id: n.id.clone(),
                    url: n.url.clone(),
                    weight: n.weight,
                    max_inflight: n.max_inflight,
                    tags: n.tags.clone(),
                    can_execute: true,
                    version: None,
                    mode: Some("node".into()),
                    platform: n.platform.clone(),
                    disabled_models: None,
                }).await;
            }
            for provider_cfg in &config.provider {
                // FIX-HTTP-REGISTER: HTTP OpenAI-compatible providers must
                // register as HTTP upstreams, never as CLI providers.
                // (Previously this loop CLI-registered every entry, so
                // toml HTTP providers such as 9router/nvidia were ignored
                // at serve startup and only appeared via lazy fallbacks.)
                if provider_cfg.provider_type == agentgate::provider::mappings::HTTP_PROVIDER_TYPE {
                    registry.register_http_provider(provider_cfg).await;
                    continue;
                }
                // Bridge-capable agents use the MCP bridge adapter (spec_tooling.md §12);
                // set `bridge = false` on the provider to opt out.
                tracing::info!(id = %provider_cfg.id, transport = ?provider_cfg.transport, "Loading provider config");
                let runtime_ctx = {
                    let cfg = registry.config.read().await;
                    Some(cfg.get_runtime_context())
                };
                let provider = agentgate::provider::build_cli_provider(
                    provider_cfg,
                    Some(registry.bridge.clone()),
                    Some(&config.bridge),
                    Some(&config.limits),
                    runtime_ctx,
                );
                registry.register(provider).await;

                // Also register native (non-bridge) provider for chat-only requests
                // and for model scanning (models_cmd). Register for ALL providers
                // so /v1/models shows scanned models from CLI, not just configured.
                let native_provider = Some(Box::new(agentgate::provider::CliProviderImpl::new(provider_cfg.clone(), None)) as Box<dyn agentgate::provider::CliProvider + Send + Sync>);
                if let Some(np) = native_provider {
                    registry.register_native(np).await;
                }
            }
            // FIX-MODEL-CACHE-01: pre-populate model cache from static config
            // (agentgate.toml [[provider]] models = [...]). This makes the first
            // /v1/models a cache hit instead of paying the full CLI scan cost.
            registry.pre_populate_cache(&config.provider).await;
            registry.bridge.sweep_orphan_session_dirs().await;
            registry.bridge.sweep_orphan_pids_on_startup().await;
            registry.bridge.sweep_orphan_cli_processes().await;
            registry.bridge.start_cleanup_task().await;
            let registry = Arc::new(registry);
            ServiceRegistry::start_quota_watcher(&registry);
            // Warm the model cache in the background so the first
            // `/v1/models` (and the UI's fetch-models check) is a cache hit
            // instead of paying the full CLI scan cost.
            {
                let warm = registry.clone();
                tokio::spawn(async move { warm.warm_model_cache().await });
            }
            agentgate::provider::spawn_session_workdir_janitor(config.limits.session_workdir_max_age_hours);
            let cluster_for_join = registry.cluster.clone();
            let service_for_join = registry.clone();
            let app = api().with_state(registry);
            // Wire CORS if enabled in config
            let app = if config.server.cors {
                use tower_http::cors::{Any, CorsLayer};
                app.layer(CorsLayer::new().allow_origin(Any).allow_methods(Any).allow_headers(Any))
            } else {
                app
            };
            // Bearer auth guard when api_keys configured
            let api_keys = config.server.api_keys.clone();
            let app = if !api_keys.is_empty() && !config.auth.enabled {
                app.layer(axum::middleware::from_fn(move |req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| {
                    let keys = api_keys.clone();
                    async move {
                        // Allow health/root without auth
                        let path = req.uri().path();
                        if path == "/health" || path == "/" {
                            return next.run(req).await;
                        }
                        // Allow bridge MCP routes without API key — they use per-session tokens
                        if path.starts_with("/_bridge") {
                            return next.run(req).await;
                        }
                        let auth = req.headers().get(axum::http::header::AUTHORIZATION);
                        let ok = auth
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.strip_prefix("Bearer "))
                            .map(|t| keys.iter().any(|k| k == t))
                            .unwrap_or(false);
                        if ok {
                            next.run(req).await
                        } else {
                            axum::response::Response::builder()
                                .status(axum::http::StatusCode::UNAUTHORIZED)
                                .header(axum::http::header::CONTENT_TYPE, "application/json")
                                .body(axum::body::Body::from(r#"{"error":{"message":"Invalid API key","type":"invalid_request_error"}}"#))
                                .unwrap()
                        }
                    }
                }))
            } else {
                app
            };
            // FIX-KEYSTORE: lifecycle-backed auth layer (installed only when enabled).
            let app = if config.auth.enabled {
                app.layer(axum::middleware::from_fn(agentgate::keystore::auth_middleware))
            } else {
                app
            };
            // CSRF guard for cookie-authenticated portal mutations (§3)
            let app = app.layer(axum::middleware::from_fn({
                async move |req: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| {
                    let headers = req.headers().clone();
                    let method = req.method().clone();
                    let path = req.uri().path().to_string();
                    let is_mutating = matches!(
                        method,
                        axum::http::Method::POST
                            | axum::http::Method::PUT
                            | axum::http::Method::PATCH
                            | axum::http::Method::DELETE
                    );
                    // Login itself must never be blocked by a stale cookie:
                    // the browser sends it automatically and the user has no
                    // way to attach a CSRF header before a session exists.
                    let csrf_exempt = path == "/auth/login";
                    if is_mutating
                        && !csrf_exempt
                        && headers
                            .get(axum::http::header::COOKIE)
                            .and_then(|v| v.to_str().ok())
                            .map(|c| c.contains("ag_portal="))
                            .unwrap_or(false)
                        && headers
                            .get(axum::http::header::HeaderName::from_static("x-portal-csrf"))
                            .and_then(|v| v.to_str().ok())
                            != Some("1")
                    {
                        return axum::response::Response::builder()
                            .status(axum::http::StatusCode::FORBIDDEN)
                            .header(
                                axum::http::header::CONTENT_TYPE,
                                "application/json",
                            )
                            .body(axum::body::Body::from(
                                r#"{"error":{"message":"CSRF header required","type":"invalid_request_error"}}"#,
                            ))
                            .unwrap();
                    }
                    next.run(req).await
                }
            }));
            // Warn if binding non-loopback without keys
            if config.server.api_keys.is_empty() && !config.auth.enabled && (host == "0.0.0.0" || host == "::") {
                tracing::warn!("Binding to {} without api_keys: service is open to the network", host);
            }
            let cluster_mode = config.cluster.mode.trim().to_ascii_lowercase();
            match cluster_mode.as_str() {
                "standalone" | "master" | "node" => {
                    tracing::info!("Cluster mode={} node_id={} master_can_execute={}", cluster_mode, config.cluster.node_id, config.cluster.master.can_execute);
                }
                _ => {
                    tracing::warn!("Unknown cluster.mode='{}' (expected standalone|master|node); continuing as configured", config.cluster.mode);
                }
            }
            if cluster_mode == "node" {
                let cfg_for_join = config.clone();
                let cluster_registry = cluster_for_join.clone();
                let service_registry = service_for_join.clone();
                tokio::spawn(async move {
                    agentgate::cluster::node_join_loop(cfg_for_join, cluster_registry, service_registry).await;
                });
            }
            agentgate::portal::install_event_sender(tokio::sync::broadcast::channel(512).0);
            tracing::info!("Starting server on {}", bind_addr);
            let listener = TcpListener::bind(bind_addr.as_str()).await?;

            // Graceful shutdown on SIGTERM/SIGINT.
            // FIX-SIGTERM: handle SIGTERM explicitly so external stop/signal doesn't
            // kill the process abruptly and drop in-flight SSE streams.
            let graceful = async {
                let ctrl_c = async {
                    signal::ctrl_c().await.ok();
                };

                #[cfg(unix)]
                let terminate = async {
                    match signal::unix::signal(signal::unix::SignalKind::terminate()) {
                        Ok(mut sig) => {
                            sig.recv().await;
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "Failed to install SIGTERM handler");
                            std::future::pending::<()>().await;
                        }
                    }
                };

                #[cfg(not(unix))]
                let terminate = std::future::pending::<()>();

                tokio::select! {
                    _ = ctrl_c => { tracing::info!("Received SIGINT/Ctrl-C, starting graceful shutdown"); }
                    _ = terminate => { tracing::info!("Received SIGTERM, starting graceful shutdown"); }
                }
            };

            let serve_result = axum::serve(listener, app)
                .with_graceful_shutdown(graceful)
                .await;

            match &serve_result {
                Ok(()) => tracing::info!("Server shutdown completed gracefully"),
                Err(e) => tracing::error!(error = %e, "Server returned error"),
            }
            serve_result?;
        }
        Commands::Modelfree(ModelfreeCommand::Enable) => {
            let registry = ServiceRegistry::with_config(
                config.routing.clone(),
                config.bridge.clone(),
                config.reasoning.clone(),
                config.defaults.clone(),
                ollama_cli_enabled(&config),
                config.limits.clone(),
            );
            registry.clear_free_model_quota_state().await?;
            println!("Successfully re-enabled all free models.");
        }
        Commands::Models { provider } => {
            let mut registry = ServiceRegistry::with_config(
                config.routing.clone(),
                config.bridge.clone(),
                config.reasoning.clone(),
                config.defaults.clone(),
                ollama_cli_enabled(&config),
                config.limits.clone(),
            );
            registry.register_configured(&config.provider).await;
            let provider_filter = provider.as_deref();
            let models_response = registry.list_models(provider_filter).await?;

            println!("Available models:");
            for model in &models_response.data {
                println!("  {}/{}", model.provider, model.id);
            }
        }
        Commands::Test { model, prompt } => {
            let mut registry = ServiceRegistry::new()
                .with_reasoning(config.reasoning.clone())
                .with_ollama_cli_mode(ollama_cli_enabled(&config));
            registry.register_configured(&config.provider).await;
            let request = ChatCompletionRequest {
                model: model.clone(),
                messages: vec![ChatMessage {
                    role: MessageRole::User,
                    content: Some(prompt.clone()),
                    reasoning_content: None,
                    tool_calls: None,
                    tool_call_id: None,
                    name: None,
                }],
                ..Default::default()
            };
            // Never block forever: a missing model or a CLI that does not exit
            // would otherwise hang this command indefinitely.
            let timeout_secs = std::env::var("AGENTGATE_TEST_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(180);
            let response = match tokio::time::timeout(
                std::time::Duration::from_secs(timeout_secs),
                registry.chat_completion(request),
            )
            .await
            {
                Ok(result) => result?,
                Err(_) => anyhow::bail!(
                    "test request for '{}' timed out after {}s",
                    model,
                    timeout_secs
                ),
            };
            println!("Model: {}", response.model);
            println!("Content: {}", response.choices[0].message.content.as_deref().unwrap_or(""));
        }
        Commands::Init { force } => {
            let path = agentgate::config::write_default_config(args.config.as_deref(), *force).await?;
            println!("Config file written to {}", path.display());
        }
        Commands::Status => {
            agentgate::cli::execute_status(&config).await?;
        }
        Commands::Logs { tail } => {
            agentgate::cli::execute_logs(&config, Some(*tail)).await?;
        }
        Commands::Doctor {
            probe_reasoning,
            probe_chain,
            matrix,
            host,
            port,
            seconds,
            follow,
        } => {
            if *matrix {
                agentgate::doctor::print_matrix();
            } else if *probe_reasoning {
                let window = if *follow { None } else { Some(*seconds) };
                agentgate::doctor::run_probe(host, *port, window).await?;
            } else if *probe_chain {
                let mut registry =
                    ServiceRegistry::with_config(
                        config.routing.clone(),
                        config.bridge.clone(),
                        config.reasoning.clone(),
                        config.defaults.clone(),
                        ollama_cli_enabled(&config),
                        config.limits.clone(),
                    );
                registry.register_configured(&config.provider).await;
                agentgate::doctor::run_probe_chain(&registry, host, *port, *seconds).await?;
            } else {
                let mut registry =
                    ServiceRegistry::with_config(
                        config.routing.clone(),
                        config.bridge.clone(),
                        config.reasoning.clone(),
                        config.defaults.clone(),
                        ollama_cli_enabled(&config),
                        config.limits.clone(),
                    );
                registry.register_configured(&config.provider).await;
                agentgate::doctor::run_report(&registry).await;
            }
        }
        Commands::SpikeBridge { cli, model, port, prompt, timeout } => {
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            let config = match &args.config {
                Some(path) => {
                    let content = tokio::fs::read_to_string(path).await?;
                    toml::from_str::<agentgate::config::Config>(&content)?
                }
                None => agentgate::config::load_config().await?,
            }.apply_env_overrides();
            let _report = rt.block_on(run_spike_bridge(SpikeConfig {
                cli_type: cli.clone(),
                model: model.clone(),
                bridge_port: *port,
                session_id: None,
                keep_alive: Some(timeout.to_string()),
                prompt: prompt.clone(),
            }))?;
            println!("\nSpike-bridge completed.");
            eprintln!("Spike-bridge completed. (report saved if compat file written)");
        }
        Commands::SelfUpdate { master, version, token, restart } => {
            let master_url = master
                .clone()
                .or_else(|| {
                    let u = config.cluster.master_url.clone().unwrap_or_default();
                    let u = u.trim().to_string();
                    if u.is_empty() { None } else { Some(u) }
                })
                .ok_or_else(|| anyhow::anyhow!("--master is required (or set cluster.master_url in config)"))?;
            let master_url = master_url.trim_end_matches('/').to_string();
            let ver = version.trim().to_string();
            if ver.is_empty() || ver.starts_with('.') || ver.contains("..") || !ver.chars().all(|c| c.is_ascii_alphanumeric() || c=='.' || c=='-' || c=='_') {
                anyhow::bail!("invalid --version '{ver}'");
            }
            let artifact = if cfg!(windows) { format!("{ver}.exe") } else { ver.clone() };
            let url = format!("{master_url}/admin/releases/{artifact}");
            let token_val = token
                .clone()
                .or_else(|| std::env::var("AGENTGATE_ADMIN_API_KEY").ok().filter(|v| !v.trim().is_empty()))
                .unwrap_or_default();
            println!("Self-update: downloading {url}");
            let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(300)).build()?;
            let mut req = client.get(&url);
            if !token_val.is_empty() {
                req = req.header("x-agentgate-admin-key", &token_val).bearer_auth(&token_val);
            }
            let resp = req.send().await?;
            let status = resp.status();
            let header_sha = resp.headers().get("x-agentgate-sha256").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                anyhow::bail!("download failed: {} {}", status, body.chars().take(400).collect::<String>());
            }
            let bytes = resp.bytes().await?;
            if bytes.is_empty() { anyhow::bail!("downloaded empty artifact"); }
            let sha = agentgate::cluster::sha256_hex(&bytes);
            if !header_sha.is_empty() && !header_sha.eq_ignore_ascii_case(&sha) {
                anyhow::bail!("sha256 mismatch: header {} body {}", header_sha, sha);
            }
            println!("Downloaded {} bytes sha256={sha}", bytes.len());
            let outcome = agentgate::cluster::perform_binary_update(&bytes, &ver, &sha)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("Updated: status={} version={} sha256={} backup={:?} restart_scheduled={}", outcome.status, outcome.version, outcome.sha256, outcome.backup_path, outcome.restart_scheduled);
            if *restart && !outcome.restart_scheduled {
                println!("Restart was not scheduled automatically; restart the agentgate service manually.");
            }
        }
        Commands::McpShim { session, token, host, port } => {
            // FIX-SHIM-TOOLS-FILE: all config builders pass the tool schemas
            // via AGENTGATE_SHIM_TOOLS_FILE (Windows env blocks truncate large
            // inline values), but this loader only read AGENTGATE_SHIM_TOOLS —
            // the shim exited code 1 ("env var required"), opencode reported
            // "mcp connect failed server=agentgate", and bridged client tools
            // (ExecCommand/Read/Glob/...) never reached the model. Fall back
            // to the file when the inline env var is absent/empty.
            let tools_json = match std::env::var("AGENTGATE_SHIM_TOOLS") {
                Ok(v) if !v.trim().is_empty() => v,
                _ => {
                    let file = std::env::var("AGENTGATE_SHIM_TOOLS_FILE")
                        .map_err(|e| anyhow::anyhow!("AGENTGATE_SHIM_TOOLS_FILE env var required (and AGENTGATE_SHIM_TOOLS unset): {}", e))?;
                    std::fs::read_to_string(&file)
                        .map_err(|e| anyhow::anyhow!("Failed to read AGENTGATE_SHIM_TOOLS_FILE {}: {}", file, e))?
                }
            };
            let tools: Vec<agentgate::bridge::ToolSchema> = serde_json::from_str(&tools_json)
                .map_err(|e| anyhow::anyhow!("Failed to parse shim tools JSON: {}", e))?;
            let tool_names_preview: String = tools
                .iter()
                .take(20)
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join(",");
            tracing::info!(
                session_id = %session,
                n_tools = tools.len(),
                tool_names = %tool_names_preview,
                "MCP shim loaded tools"
            );

            let config = agentgate::provider::bridge::shim::ShimConfig {
                session_id: session.clone(),
                session_token: token.clone(),
                bridge_host: host.clone(),
                bridge_port: *port,
                tools,
            };

            run_stdio_shim(config).await?;
        }
    }

    Ok(())
}





