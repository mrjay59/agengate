//! Minimal Prometheus-compatible metrics for agentgate (spec_tooling.md §15).
//!
//! Design: no external crate — counters/gauges are `AtomicU64`, the two
//! histograms are `sum + count` accumulators. Exposed at `GET /_metrics`
//! as Prometheus text format.

use std::sync::atomic::{AtomicU64, Ordering};

/// Cardinality guard for the labeled counter/gauge maps below. Prometheus
/// series keys are built from client-controlled or open-ended labels (HTTP
/// path, key_id, target, ...), so without a cap they grow for the lifetime of
/// the process. When a new series would cross this limit, an arbitrary half of
/// the series is evicted. Metrics are counters/gauges — dropping history on
/// overflow is preferable to unbounded memory growth.
pub const MAX_LABEL_SERIES: usize = 2048;

#[derive(Debug, Default)]
pub struct Metrics {
    /// Runs currently executing (gated by classification).
    pub runs_active: AtomicU64,
    /// Runs currently Parked waiting for the client resume request.
    pub runs_parked: AtomicU64,
    /// Bridge keepalive ticks emitted.
    pub bridge_keepalive_ticks: AtomicU64,
    /// Resume attempts that succeeded.
    pub resume_ok: AtomicU64,
    /// Resume attempts served via replay fallback.
    pub resume_replay: AtomicU64,
    /// Resume attempts rejected with a conflict.
    pub resume_conflict: AtomicU64,
    /// Non-bridge tool observed (guard trip).
    pub guard_violations: AtomicU64,
    /// Successful CLI exits observed.
    pub cli_exit_ok: AtomicU64,
    /// Failed CLI exits observed.
    pub cli_exit_error: AtomicU64,
    /// Total time spent waiting for client tool results (histogram, sum).
    pub tool_wait_ms_sum: AtomicU64,
    /// Number of held tool results observed (histogram, count).
    pub tool_wait_ms_count: AtomicU64,
    /// Total time spent acquiring provider semaphore permits (histogram, sum).
    pub semaphore_wait_ms_sum: AtomicU64,
    /// Number of semaphore acquisition observations.
    pub semaphore_wait_ms_count: AtomicU64,
    /// Sum of time-to-first-token / first byte, ms.
    pub ttft_ms_sum: AtomicU64,
    /// Count of ttft observations.
    pub ttft_ms_count: AtomicU64,
    /// Active permit holders per provider (gauge map: provider -> count).
    pub provider_concurrency: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Total HTTP requests by method, path, status.
    pub http_requests_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Total provider calls by provider, model, status.
    pub provider_calls_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Total bridge sessions by provider, status.
    pub bridge_sessions_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Total bridge continuations by provider, status.
    pub bridge_continuations_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Model cache hits by provider.
    pub model_cache_hits_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Model cache misses by provider.
    pub model_cache_misses_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Tools injected by provider, model_type (free/paid).
    pub tool_injected_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Errors by component, error_type.
    pub errors_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Quota / free-limit errors (HTTP 429) by provider, model.
    /// FIX-QUOTA-METRIC: makes free-tier exhaustion observable.
    pub quota_errors_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// FIX-QUOTA-ACCOUNTING: accounted tokens by direction/provider/model/key_id.
    pub quota_tokens_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// FIX-QUOTA-ACCOUNTING: accounted content bytes by direction/provider/model/key_id.
    pub quota_bytes_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// FIX-QUOTA-ACCOUNTING: quota denials by scope/reason.
    pub quota_denied_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// FIX-KEYSTORE: key usage counter by key_id.
    pub key_usage_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Token Saver: prompt bytes by provider/model.
    pub prompt_bytes_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Token Saver: prompt observation count by provider/model.
    pub prompt_requests_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Token Saver: response/usage tokens by direction/provider/model.
    pub response_tokens_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Token Saver: provider spawn attempts by provider/model.
    pub provider_spawns_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Token Saver: failover events by provider/from/to/reason.
    pub failover_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Token Saver: quota cooldown state changes by provider/model/state.
    pub quota_cooldown_events_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,

    // ---- Phase 5 observability (spec §14) --------------------------------
    /// HTTP upstream requests by provider, model, target, result, mode.
    pub http_upstream_requests_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// HTTP upstream errors by provider, model, transport class.
    pub http_upstream_errors_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Sum of HTTP upstream request latencies in milliseconds.
    pub http_upstream_latency_ms_sum: AtomicU64,
    /// Count of HTTP upstream latency observations.
    pub http_upstream_latency_ms_count: AtomicU64,
    /// Per-(provider,model) latency accumulator: (sum_ms, count).
    pub http_upstream_latency_by_model: std::sync::Mutex<std::collections::HashMap<String, (u64, u64)>>,
    /// Proxy selections by provider, proxy, strategy.
    pub proxy_selected_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// Proxy errors by provider, proxy, transport class.
    pub proxy_errors_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// LB selections by pool, from_model, to_model, reason.
    pub lb_selection_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    /// LB fallbacks by pool, to_model, reason.
    pub lb_fallback_total: std::sync::Mutex<std::collections::HashMap<String, u64>>,
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            runs_active: AtomicU64::new(0),
            runs_parked: AtomicU64::new(0),
            bridge_keepalive_ticks: AtomicU64::new(0),
            resume_ok: AtomicU64::new(0),
            resume_replay: AtomicU64::new(0),
            resume_conflict: AtomicU64::new(0),
            guard_violations: AtomicU64::new(0),
            cli_exit_ok: AtomicU64::new(0),
            cli_exit_error: AtomicU64::new(0),
            tool_wait_ms_sum: AtomicU64::new(0),
            tool_wait_ms_count: AtomicU64::new(0),
            semaphore_wait_ms_sum: AtomicU64::new(0),
            semaphore_wait_ms_count: AtomicU64::new(0),
            ttft_ms_sum: AtomicU64::new(0),
            ttft_ms_count: AtomicU64::new(0),
            provider_concurrency: std::sync::Mutex::new(std::collections::HashMap::new()),
            http_requests_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            provider_calls_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            bridge_sessions_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            bridge_continuations_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            model_cache_hits_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            model_cache_misses_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            tool_injected_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            errors_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            quota_errors_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            quota_tokens_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            quota_bytes_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            quota_denied_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            key_usage_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            prompt_bytes_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            prompt_requests_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            response_tokens_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            provider_spawns_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            failover_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            quota_cooldown_events_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            http_upstream_requests_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            http_upstream_errors_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            http_upstream_latency_ms_sum: AtomicU64::new(0),
            http_upstream_latency_ms_count: AtomicU64::new(0),
            http_upstream_latency_by_model: std::sync::Mutex::new(std::collections::HashMap::new()),
            proxy_selected_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            proxy_errors_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            lb_selection_total: std::sync::Mutex::new(std::collections::HashMap::new()),
            lb_fallback_total: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn dec(gauge: &AtomicU64) {
        // Saturate at zero instead of wrapping.
        loop {
            let cur = gauge.load(Ordering::Relaxed);
            if cur == 0 {
                return;
            }
            if gauge.compare_exchange_weak(cur, cur - 1, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                return;
            }
        }
    }

    pub fn mark_run_started(&self) {
        self.runs_active.fetch_add(1, Ordering::Relaxed);
    }

    pub fn mark_run_ended(&self) {
        Self::dec(&self.runs_active);
    }

    pub fn mark_run_parked(&self) {
        self.runs_parked.fetch_add(1, Ordering::Relaxed);
    }

    pub fn mark_run_unparked(&self) {
        Self::dec(&self.runs_parked);
    }

    pub fn record_resume(&self, result: &str) {
        match result {
            "ok" => self.resume_ok.fetch_add(1, Ordering::Relaxed),
            "replay" => self.resume_replay.fetch_add(1, Ordering::Relaxed),
            "conflict" => self.resume_conflict.fetch_add(1, Ordering::Relaxed),
            _ => 0,
        };
    }

    pub fn record_guard_violation(&self) {
        self.guard_violations.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_cli_exit(&self, success: bool) {
        if success {
            self.cli_exit_ok.fetch_add(1, Ordering::Relaxed);
        } else {
            self.cli_exit_error.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn observe_tool_wait(&self, ms: u64) {
        self.tool_wait_ms_sum.fetch_add(ms, Ordering::Relaxed);
        self.tool_wait_ms_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn observe_semaphore_wait(&self, ms: u64) {
        self.semaphore_wait_ms_sum.fetch_add(ms, Ordering::Relaxed);
        self.semaphore_wait_ms_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn observe_ttft(&self, ms: u64) {
        self.ttft_ms_sum.fetch_add(ms, Ordering::Relaxed);
        self.ttft_ms_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_provider_concurrency(&self, provider: &str, delta: i64) {
        let key = format!("provider=\"{}\"", provider);
        let mut map = self.provider_concurrency.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(&key) {
            Self::cap_map(&mut map);
        }
        let v = map.entry(key).or_insert(0);
        *v = (*v as i64 + delta).max(0) as u64;
    }

    pub fn record_bridge_keepalive(&self) {
        self.bridge_keepalive_ticks.fetch_add(1, Ordering::Relaxed);
    }

    // New granular metrics methods
    /// Evict an arbitrary half of a label map when it hits the cardinality cap.
    /// Called only when inserting a *new* series, so hot existing series are
    /// never dropped and steady-state maps well below the cap are untouched.
    fn cap_map<V>(map: &mut std::collections::HashMap<String, V>) {
        if map.len() >= MAX_LABEL_SERIES {
            let victims: Vec<String> = map.keys().take(MAX_LABEL_SERIES / 2).cloned().collect();
            for k in victims {
                map.remove(&k);
            }
        }
    }

    fn increment_map(map: &std::sync::Mutex<std::collections::HashMap<String, u64>>, key: &str) {
        let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(key) {
            Self::cap_map(&mut map);
        }
        map.entry(key.to_string()).and_modify(|v| *v += 1).or_insert(1);
    }

    pub fn record_http_request(&self, method: &str, path: &str, status: u16) {
        let key = format!("method=\"{}\",path=\"{}\",status=\"{}\"", method, path, status);
        Self::increment_map(&self.http_requests_total, &key);
    }

    pub fn record_provider_call(&self, provider: &str, model: &str, success: bool) {
        let status = if success { "ok" } else { "error" };
        let key = format!("provider=\"{}\",model=\"{}\",status=\"{}\"", provider, model, status);
        Self::increment_map(&self.provider_calls_total, &key);
    }

    pub fn record_bridge_session(&self, provider: &str, success: bool) {
        let status = if success { "ok" } else { "error" };
        let key = format!("provider=\"{}\",status=\"{}\"", provider, status);
        Self::increment_map(&self.bridge_sessions_total, &key);
    }

    pub fn record_bridge_continuation(&self, provider: &str, success: bool) {
        let status = if success { "ok" } else { "error" };
        let key = format!("provider=\"{}\",status=\"{}\"", provider, status);
        Self::increment_map(&self.bridge_continuations_total, &key);
    }

    pub fn record_model_cache_hit(&self, provider: &str) {
        let key = format!("provider=\"{}\"", provider);
        Self::increment_map(&self.model_cache_hits_total, &key);
    }

    pub fn record_model_cache_miss(&self, provider: &str) {
        let key = format!("provider=\"{}\"", provider);
        Self::increment_map(&self.model_cache_misses_total, &key);
    }

    pub fn record_tool_injected(&self, provider: &str, is_free_model: bool) {
        let model_type = if is_free_model { "free" } else { "paid" };
        let key = format!("provider=\"{}\",model_type=\"{}\"", provider, model_type);
        Self::increment_map(&self.tool_injected_total, &key);
    }

    pub fn record_error(&self, component: &str, error_type: &str) {
        let key = format!("component=\"{}\",error_type=\"{}\"", component, error_type);
        Self::increment_map(&self.errors_total, &key);
    }

    /// FIX-QUOTA-METRIC: record a provider.free-limit / HTTP 429 event.
    pub fn record_quota_error(&self, provider: &str, model: &str) {
        let key = format!("provider=\"{}\",model=\"{}\"", provider, model);
        Self::increment_map(&self.quota_errors_total, &key);
    }

    // ---- Phase 5 observability (spec §14) --------------------------------

    fn add_map(map: &std::sync::Mutex<std::collections::HashMap<String, u64>>, key: &str, amount: u64) {
        let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(key) {
            Self::cap_map(&mut map);
        }
        map.entry(key.to_string())
            .and_modify(|v| *v = v.saturating_add(amount))
            .or_insert(amount);
    }

    /// Record one HTTP upstream attempt with result (`ok`/`error`) and mode.
    pub fn record_http_upstream_request(&self, provider: &str, model: &str, target: &str, result: &str, mode: &str) {
        let key = format!(
            "provider=\"{}\",model=\"{}\",target=\"{}\",result=\"{}\",mode=\"{}\"",
            provider, model, target, result, mode
        );
        Self::increment_map(&self.http_upstream_requests_total, &key);
    }

    /// Record a classified HTTP upstream error (see `TransportErrorClass`).
    pub fn record_http_upstream_error(&self, provider: &str, model: &str, class: &str) {
        let key = format!("provider=\"{}\",model=\"{}\",class=\"{}\"", provider, model, class);
        Self::increment_map(&self.http_upstream_errors_total, &key);
    }

    pub fn observe_http_upstream_latency(&self, provider: &str, model: &str, ms: u64) {
        self.http_upstream_latency_ms_sum.fetch_add(ms, Ordering::Relaxed);
        self.http_upstream_latency_ms_count.fetch_add(1, Ordering::Relaxed);
        let key = format!("provider=\"{}\",model=\"{}\"", provider, model);
        let mut map = self.http_upstream_latency_by_model.lock().unwrap_or_else(|e| e.into_inner());
        if !map.contains_key(&key) {
            Self::cap_map(&mut map);
        }
        let entry = map.entry(key).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(ms);
        entry.1 = entry.1.saturating_add(1);
    }

    /// Record token usage (direction = `in` or `out`).
    pub fn record_quota_tokens(&self, direction: &str, provider: &str, model: &str, key_id: &str, amount: u64) {
        let key = format!(
            "direction=\"{}\",provider=\"{}\",model=\"{}\",key_id=\"{}\"",
            direction, provider, model, key_id
        );
        Self::add_map(&self.quota_tokens_total, &key, amount);
    }

    /// Record content byte usage (direction = `in` or `out`).
    pub fn record_quota_bytes(&self, direction: &str, provider: &str, model: &str, key_id: &str, amount: u64) {
        let key = format!(
            "direction=\"{}\",provider=\"{}\",model=\"{}\",key_id=\"{}\"",
            direction, provider, model, key_id
        );
        Self::add_map(&self.quota_bytes_total, &key, amount);
    }

    pub fn record_quota_denied(&self, scope: &str, reason: &str) {
        let key = format!("scope=\"{}\",reason=\"{}\"", scope, reason);
        Self::increment_map(&self.quota_denied_total, &key);
    }

    pub fn record_key_usage(&self, key_id: &str) {
        let key = format!("key_id=\"{}\"", key_id);
        Self::increment_map(&self.key_usage_total, &key);
    }

    pub fn observe_prompt_bytes(&self, provider: &str, model: &str, bytes: u64) {
        let key = format!("provider=\"{}\",model=\"{}\"", provider, model);
        Self::add_map(&self.prompt_bytes_total, &key, bytes);
        Self::increment_map(&self.prompt_requests_total, &key);
    }

    pub fn record_response_tokens(&self, provider: &str, model: &str, direction: &str, tokens: u64) {
        let key = format!("provider=\"{}\",model=\"{}\",direction=\"{}\"", provider, model, direction);
        Self::add_map(&self.response_tokens_total, &key, tokens);
    }

    pub fn record_provider_spawn(&self, provider: &str, model: &str) {
        let key = format!("provider=\"{}\",model=\"{}\"", provider, model);
        Self::increment_map(&self.provider_spawns_total, &key);
    }

    pub fn record_failover(&self, provider: &str, from_model: &str, to_model: &str, reason: &str) {
        let key = format!(
            "provider=\"{}\",from_model=\"{}\",to_model=\"{}\",reason=\"{}\"",
            provider, from_model, to_model, reason
        );
        Self::increment_map(&self.failover_total, &key);
    }

    pub fn record_quota_cooldown_event(&self, provider: &str, model: &str, state: &str) {
        let key = format!("provider=\"{}\",model=\"{}\",state=\"{}\"", provider, model, state);
        Self::increment_map(&self.quota_cooldown_events_total, &key);
    }

    pub fn record_proxy_selected(&self, provider: &str, proxy: &str, strategy: &str) {
        let key = format!("provider=\"{}\",proxy=\"{}\",strategy=\"{}\"", provider, proxy, strategy);
        Self::increment_map(&self.proxy_selected_total, &key);
    }

    pub fn record_proxy_error(&self, provider: &str, proxy: &str, class: &str) {
        let key = format!("provider=\"{}\",proxy=\"{}\",class=\"{}\"", provider, proxy, class);
        Self::increment_map(&self.proxy_errors_total, &key);
    }

    /// Plural alias used by the gateway/proxy-pool workstream (same counter).
    pub fn record_proxy_errors(&self, provider: &str, proxy: &str, class: &str) {
        self.record_proxy_error(provider, proxy, class);
    }

    pub fn record_lb_selection(&self, pool: &str, from_model: &str, to_model: &str, reason: &str) {
        let key = format!(
            "pool=\"{}\",from_model=\"{}\",to_model=\"{}\",reason=\"{}\"",
            pool, from_model, to_model, reason
        );
        Self::increment_map(&self.lb_selection_total, &key);
    }

    pub fn record_lb_fallback(&self, pool: &str, to_model: &str, reason: &str) {
        let key = format!("pool=\"{}\",to_model=\"{}\",reason=\"{}\"", pool, to_model, reason);
        Self::increment_map(&self.lb_fallback_total, &key);
    }

    fn ms(v: u64) -> f64 {
        v as f64 / 1000.0
    }

    pub fn render_prometheus(&self) -> String {
        fn line(out: &mut String, metric: &str, value: f64) {
            out.push_str(metric);
            out.push(' ');
            out.push_str(&value.to_string());
            out.push('\n');
        }
        let mut out = String::with_capacity(1024);
        line(&mut out, "agentgate_runs_active", self.runs_active.load(Ordering::Relaxed) as f64);
        line(&mut out, "agentgate_runs_parked", self.runs_parked.load(Ordering::Relaxed) as f64);
        line(&mut out, "agentgate_bridge_keepalive_ticks_total", self.bridge_keepalive_ticks.load(Ordering::Relaxed) as f64);
        
        // resume_total with labels per spec
        let resume_ok = self.resume_ok.load(Ordering::Relaxed) as f64;
        let resume_replay = self.resume_replay.load(Ordering::Relaxed) as f64;
        let resume_conflict = self.resume_conflict.load(Ordering::Relaxed) as f64;
        out.push_str("agentgate_resume_total{result=\"ok\"} ");
        out.push_str(&resume_ok.to_string());
        out.push('\n');
        out.push_str("agentgate_resume_total{result=\"replay\"} ");
        out.push_str(&resume_replay.to_string());
        out.push('\n');
        out.push_str("agentgate_resume_total{result=\"conflict\"} ");
        out.push_str(&resume_conflict.to_string());
        out.push('\n');
        
        line(&mut out, "agentgate_guard_violations_total", self.guard_violations.load(Ordering::Relaxed) as f64);
        
        // cli_exit_total with labels per spec
        let cli_exit_ok = self.cli_exit_ok.load(Ordering::Relaxed) as f64;
        let cli_exit_error = self.cli_exit_error.load(Ordering::Relaxed) as f64;
        out.push_str("agentgate_cli_exit_total{code=\"0\"} ");
        out.push_str(&cli_exit_ok.to_string());
        out.push('\n');
        out.push_str("agentgate_cli_exit_total{code=\"1\"} ");
        out.push_str(&cli_exit_error.to_string());
        out.push('\n');
        
        line(&mut out,
            "agentgate_tool_wait_seconds_sum",
            Self::ms(self.tool_wait_ms_sum.load(Ordering::Relaxed)),
        );
        line(&mut out,
            "agentgate_tool_wait_seconds_count",
            self.tool_wait_ms_count.load(Ordering::Relaxed) as f64,
        );
        line(&mut out,
            "agentgate_ttft_seconds_sum",
            Self::ms(self.ttft_ms_sum.load(Ordering::Relaxed)),
        );
        line(&mut out,
            "agentgate_ttft_seconds_count",
            self.ttft_ms_count.load(Ordering::Relaxed) as f64,
        );
        line(&mut out,
            "agentgate_semaphore_wait_seconds_sum",
            Self::ms(self.semaphore_wait_ms_sum.load(Ordering::Relaxed)),
        );
        line(&mut out,
            "agentgate_semaphore_wait_seconds_count",
            self.semaphore_wait_ms_count.load(Ordering::Relaxed) as f64,
        );
        out
    }

    fn render_map_metrics(&self, name: &str, map: &std::sync::Mutex<std::collections::HashMap<String, u64>>) -> String {
        let mut out = String::new();
        for (key, value) in map.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            out.push_str(name);
            out.push('{');
            out.push_str(key);
            out.push_str("} ");
            out.push_str(&value.to_string());
            out.push('\n');
        }
        out
    }

    pub fn render_prometheus_full(&self) -> String {
        let mut out = self.render_prometheus();
        out.push_str(&self.render_map_metrics("agentgate_http_requests_total", &self.http_requests_total));
        out.push_str(&self.render_map_metrics("agentgate_provider_calls_total", &self.provider_calls_total));
        out.push_str(&self.render_map_metrics("agentgate_bridge_sessions_total", &self.bridge_sessions_total));
        out.push_str(&self.render_map_metrics("agentgate_bridge_continuations_total", &self.bridge_continuations_total));
        out.push_str(&self.render_map_metrics("agentgate_model_cache_hits_total", &self.model_cache_hits_total));
        out.push_str(&self.render_map_metrics("agentgate_model_cache_misses_total", &self.model_cache_misses_total));
        out.push_str(&self.render_map_metrics("agentgate_tool_injected_total", &self.tool_injected_total));
        out.push_str(&self.render_map_metrics("agentgate_provider_concurrency", &self.provider_concurrency));
        out.push_str(&self.render_map_metrics("agentgate_errors_total", &self.errors_total));
        out.push_str(&self.render_map_metrics("agentgate_quota_errors_total", &self.quota_errors_total));

        // ---- Phase 5 observability (spec §14) -----------------------------
        fn render_line(out: &mut String, metric: &str, value: f64) {
            out.push_str(metric);
            out.push(' ');
            out.push_str(&value.to_string());
            out.push('\n');
        }
        out.push_str(&self.render_map_metrics("agentgate_http_upstream_requests_total", &self.http_upstream_requests_total));
        out.push_str(&self.render_map_metrics("agentgate_http_upstream_errors_total", &self.http_upstream_errors_total));
        render_line(&mut out, "agentgate_http_upstream_latency_ms_sum", self.http_upstream_latency_ms_sum.load(Ordering::Relaxed) as f64);
        render_line(&mut out, "agentgate_http_upstream_latency_ms_count", self.http_upstream_latency_ms_count.load(Ordering::Relaxed) as f64);
        // Labeled average latency per (provider, model) as specified in §14.
        for (labels, (sum, count)) in self
            .http_upstream_latency_by_model
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            let avg = if *count == 0 { 0.0 } else { *sum as f64 / *count as f64 };
            out.push_str("agentgate_http_upstream_latency_ms{");
            out.push_str(labels);
            out.push_str("} ");
            out.push_str(&avg.to_string());
            out.push('\n');
        }
        out.push_str(&self.render_map_metrics("agentgate_quota_tokens_total", &self.quota_tokens_total));
        out.push_str(&self.render_map_metrics("agentgate_quota_bytes_total", &self.quota_bytes_total));
        out.push_str(&self.render_map_metrics("agentgate_quota_denied_total", &self.quota_denied_total));
        out.push_str(&self.render_map_metrics("agentgate_key_usage_total", &self.key_usage_total));
        out.push_str(&self.render_map_metrics("agentgate_prompt_bytes_total", &self.prompt_bytes_total));
        out.push_str(&self.render_map_metrics("agentgate_prompt_requests_total", &self.prompt_requests_total));
        out.push_str(&self.render_map_metrics("agentgate_response_tokens_total", &self.response_tokens_total));
        out.push_str(&self.render_map_metrics("agentgate_provider_spawns_total", &self.provider_spawns_total));
        out.push_str(&self.render_map_metrics("agentgate_failover_total", &self.failover_total));
        out.push_str(&self.render_map_metrics("agentgate_quota_cooldown_events_total", &self.quota_cooldown_events_total));
        out.push_str(&self.render_map_metrics("agentgate_proxy_selected_total", &self.proxy_selected_total));
        out.push_str(&self.render_map_metrics("agentgate_proxy_errors_total", &self.proxy_errors_total));
        out.push_str(&self.render_map_metrics("agentgate_lb_selection_total", &self.lb_selection_total));
        out.push_str(&self.render_map_metrics("agentgate_lb_fallback_total", &self.lb_fallback_total));
        out
    }
}

pub static METRICS: std::sync::OnceLock<Metrics> = std::sync::OnceLock::new();

pub fn init_metrics() -> &'static Metrics {
    METRICS.get_or_init(Metrics::new)
}







