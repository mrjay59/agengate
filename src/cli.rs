use crate::config::Config;
use crate::provider::{CliProvider, CliProviderImpl};
use crate::service::ServiceRegistry;
use crate::types::{ChatCompletionRequest, MessageRole};
use crate::provider::bridge::spike::{run_spike_bridge, SpikeConfig};
use anyhow::Result;
use std::time::{Duration, Instant};
use tracing::error;

pub async fn execute_providers(config: &Config) -> Result<()> {
    let mut registry = ServiceRegistry::with_config(
        config.routing.clone(),
        config.bridge.clone(),
        config.reasoning.clone(),
        config.defaults.clone(),
        false, // ollama_cli_mode - not used for providers command
        config.limits.clone(),
    );
    for provider_cfg in &config.provider {
        // Bridge-capable agents use the MCP bridge adapter (spec_tooling.md §12).
        // Also register the native impl so `providers` reports the real binary
        // availability resolved through `resolve_binary` (nvm/npm fallbacks).
        let runtime_ctx = Some(config.get_runtime_context());
        let provider = crate::provider::build_cli_provider(
            provider_cfg,
            Some(registry.bridge.clone()),
            Some(&config.bridge),
            Some(&config.limits),
            runtime_ctx.clone(),
        );
        let available = provider.check_available().await;
        let native_available = crate::provider::CliProviderImpl::new(provider_cfg.clone(), runtime_ctx.clone())
            .check_available()
            .await;
        registry.register(provider).await;
        registry
            .register_native(Box::new(crate::provider::CliProviderImpl::new(
                provider_cfg.clone(),
                runtime_ctx,
            )))
            .await;
        let available = available || native_available;
        if available {
            tracing::info!("Provider {} is available", provider_cfg.id);
        } else {
            tracing::info!("Provider {} is NOT available", provider_cfg.id);
        }
    }

    let providers = registry.list_providers().await?;
    println!("Found {} providers:", providers.len());
    for p in &providers {
        let status = if p.is_available { "OK" } else { "MISSING" };
        println!("  {} ({})", p.id, status);
    }
    Ok(())
}

pub async fn execute_models(config: &Config, provider_filter: Option<&str>) -> Result<()> {
    let mut registry = ServiceRegistry::with_config(
        config.routing.clone(),
        config.bridge.clone(),
        config.reasoning.clone(),
        config.defaults.clone(),
        false,
        config.limits.clone(),
    );
    registry.register_configured(&config.provider).await;

    let models = registry
        .list_models(provider_filter)
        .await
        .map_err(|e| {
            error!("Failed to list models: {}", e);
            e
        })?;

    println!("Available models:");
    for model in &models.data {
        println!("  {}/{}", model.provider, model.id);
    }
    Ok(())
}

pub async fn execute_test(config: &Config, model: &str, prompt: &str) -> Result<()> {
    let mut registry = ServiceRegistry::with_config(
        config.routing.clone(),
        config.bridge.clone(),
        config.reasoning.clone(),
        config.defaults.clone(),
        false,
        config.limits.clone(),
    );
    registry.register_configured(&config.provider).await;

    let request = ChatCompletionRequest {
        model: model.to_string(),
        messages: vec![crate::types::ChatMessage {
            role: MessageRole::User,
            content: Some(prompt.to_string()),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }],
        ..Default::default()
    };

    let response = registry.chat_completion(request).await?;
    println!("Model: {}", response.model);
    println!("Content: {}", response.choices[0].message.content.as_deref().unwrap_or(""));
    Ok(())
}

pub async fn execute_init(path: Option<&std::path::Path>, force: bool) -> Result<()> {
    let written = crate::config::write_default_config(path, force).await?;
    println!("Config file written to {}", written.display());
    Ok(())
}

pub async fn execute_spike_bridge(cli: String, model: String, port: u16, prompt: String, timeout: u64) -> Result<()> {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let _config = crate::config::load_config().await?.apply_env_overrides();
    let _report = rt.block_on(run_spike_bridge(SpikeConfig {
        cli_type: cli,
        model,
        bridge_port: port,
        session_id: None,
        keep_alive: Some(timeout.to_string()),
        prompt,
    }))?;
    println!("\nSpike-bridge completed.");
    eprintln!("Spike-bridge completed. (report saved if compat file written)");
    Ok(())
}

pub async fn execute_status(config: &Config) -> Result<()> {
    let rt_context = config.get_runtime_context();
    println!("AgentGate Runtime Status:");
    println!("  Host OS: {}", rt_context.host_os);
    println!("  Node ID: {}", rt_context.node_id);
    println!("  Mode: {}", rt_context.mode);
    println!("  Current Working Directory: {}", rt_context.cwd);
    println!("  Workspace Root: {}", rt_context.workspace_root);
    println!("  Log Hint: {}", rt_context.log_hint);
    Ok(())
}

pub async fn execute_logs(config: &Config, tail: Option<usize>) -> Result<()> {
    use tokio::io::AsyncBufReadExt;
    use tokio::fs::File;
    use tokio::io::BufReader;

    let rt_context = config.get_runtime_context();
    let num_lines = tail.unwrap_or(100);

    if rt_context.host_os == "windows" {
        let log_path = &rt_context.log_hint;
        if let Ok(file) = File::open(log_path).await {
            let mut reader = BufReader::new(file);
            let mut lines: Vec<String> = Vec::new();
            let mut line = String::new();
            while reader.read_line(&mut line).await? > 0 {
                lines.push(line.clone());
                line.clear();
            }
            for line in lines.into_iter().rev().take(num_lines).rev() {
                print!("{}", line);
            }
        } else {
            println!("Log file not found: {}", log_path);
        }
    } else {
        let cmd = format!("journalctl -u agentgate.service --since '1 hour ago' -n {} -f", num_lines);
        let output = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .output()
            .await?;
        
        if output.status.success() {
            println!("{}", String::from_utf8_lossy(&output.stdout));
        } else {
            eprintln!("Failed to execute log command: {}", String::from_utf8_lossy(&output.stderr));
        }
    }
    Ok(())
}




