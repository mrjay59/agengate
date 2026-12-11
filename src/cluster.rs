use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::service::QuotaDisabledModel;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeRecord {
    pub id: String,
    pub url: String,
    pub mode: String,
    #[serde(default = "default_weight")]
    pub weight: u32,
    #[serde(default = "default_max_inflight")]
    pub max_inflight: u32,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub can_execute: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub last_seen_ms: u64,
    #[serde(default)]
    pub healthy: bool,
    #[serde(default)]
    pub inflight: u32,
    #[serde(default)]
    pub drained: bool,
    #[serde(default)]
    pub disabled_models: HashMap<String, QuotaDisabledModel>,
}

fn default_weight() -> u32 { 1 }
fn default_max_inflight() -> u32 { 8 }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinRequest {
    pub id: String,
    pub url: String,
    #[serde(default = "default_weight")]
    pub weight: u32,
    #[serde(default = "default_max_inflight")]
    pub max_inflight: u32,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub can_execute: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    pub id: String,
    #[serde(default)]
    pub inflight: Option<u32>,
    #[serde(default)]
    pub healthy: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JoinResponse {
    pub ok: bool,
    pub master_node_id: String,
    pub heartbeat_interval_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterStatus {
    pub mode: String,
    pub node_id: String,
    pub nodes: Vec<NodeRecord>,
    #[serde(default)]
    pub disabled_models: Vec<ModelDisabledNotice>,
}

/// FIX-CLUSTER-MODEL-PROPAGATION: notice that a model was disabled
/// (quota exhausted / model unavailable / deprecated) on the origin node.
/// The master records it and broadcasts it to all other nodes so every
/// node stops selecting that model without each having to fail once first.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelDisabledNotice {
    pub model: String,
    pub reason: String,
    pub retry_after_unix: u64,
    #[serde(default)]
    pub origin_node_id: Option<String>,
}

#[derive(Debug)]
pub struct ClusterRegistry {
    mode: RwLock<String>,
    node_id: RwLock<String>,
    sticky_session: RwLock<bool>,
    heartbeat_ttl: Duration,
    nodes: RwLock<HashMap<String, NodeRecord>>,
    sticky: RwLock<HashMap<String, String>>, // session_id -> node_id
    rr: RwLock<usize>,
    local_inflight: std::sync::atomic::AtomicU32,
    local_max_inflight: std::sync::atomic::AtomicU32,
    disabled_models: RwLock<HashMap<String, ModelDisabledNotice>>,
}

impl ClusterRegistry {
    pub fn new(mode: String, node_id: String, sticky_session: bool) -> Arc<Self> {
        Arc::new(Self {
            mode: RwLock::new(mode),
            node_id: RwLock::new(node_id),
            sticky_session: RwLock::new(sticky_session),
            heartbeat_ttl: Duration::from_secs(30),
            nodes: RwLock::new(HashMap::new()),
            sticky: RwLock::new(HashMap::new()),
            rr: RwLock::new(0),
            local_inflight: std::sync::atomic::AtomicU32::new(0),
            local_max_inflight: std::sync::atomic::AtomicU32::new(3),
            disabled_models: RwLock::new(HashMap::new()),
        })
    }

    pub async fn reconfigure(&self, mode: String, node_id: String, sticky_session: bool) {
        *self.mode.write().await = mode;
        *self.node_id.write().await = node_id;
        *self.sticky_session.write().await = sticky_session;
    }

    pub async fn mode_string(&self) -> String { self.mode.read().await.clone() }
    pub async fn node_id_string(&self) -> String { self.node_id.read().await.clone() }
    pub async fn sticky_session_enabled(&self) -> bool { *self.sticky_session.read().await }

    pub fn set_local_max_inflight(&self, n: u32) {
        self.local_max_inflight.store(n.max(1), std::sync::atomic::Ordering::Relaxed);
    }
    pub fn local_max_inflight(&self) -> u32 {
        self.local_max_inflight.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn local_inflight(&self) -> u32 {
        self.local_inflight.load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Try to acquire a local execution slot. Returns guard-like (acquired,bool).
    pub fn try_acquire_local_slot(&self) -> bool {
        let max = self.local_max_inflight.load(std::sync::atomic::Ordering::Relaxed).max(1);
        loop {
            let cur = self.local_inflight.load(std::sync::atomic::Ordering::Relaxed);
            if cur >= max { return false; }
            if self.local_inflight.compare_exchange(cur, cur + 1, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::Relaxed).is_ok() {
                return true;
            }
        }
    }
    pub fn release_local_slot(&self) {
        let _ = self.local_inflight.fetch_update(std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::Relaxed, |v| Some(v.saturating_sub(1)));
    }
}

pub struct LocalSlotGuard {
    registry: Arc<ClusterRegistry>,
}
impl Drop for LocalSlotGuard {
    fn drop(&mut self) {
        self.registry.release_local_slot();
    }
}
impl ClusterRegistry {
    pub fn try_acquire_local_slot_guard(self: &Arc<Self>) -> Option<LocalSlotGuard> {
        if self.try_acquire_local_slot() {
            Some(LocalSlotGuard { registry: Arc::clone(self) })
        } else {
            None
        }
    }

    pub async fn upsert_node(&self, req: JoinRequest) -> NodeRecord {
        let now = now_ms();
        let mut nodes = self.nodes.write().await;
        let prev_disabled = nodes.get(&req.id).map(|n| n.disabled_models.clone()).unwrap_or_default();
        let rec = NodeRecord {
            id: req.id.clone(),
            url: req.url,
            mode: req.mode.unwrap_or_else(|| "node".to_string()),
            weight: req.weight.max(1),
            max_inflight: req.max_inflight.max(1),
            tags: req.tags,
            can_execute: req.can_execute,
            version: req.version,
            last_seen_ms: now,
            healthy: true,
            inflight: nodes.get(&req.id).map(|n| n.inflight).unwrap_or(0),
            drained: nodes.get(&req.id).map(|n| n.drained).unwrap_or(false),
            disabled_models: prev_disabled,
        };
        nodes.insert(req.id.clone(), rec.clone());
        rec
    }

    pub async fn heartbeat(&self, req: HeartbeatRequest) -> bool {
        let mut nodes = self.nodes.write().await;
        if let Some(n) = nodes.get_mut(&req.id) {
            n.last_seen_ms = now_ms();
            if let Some(inflight) = req.inflight { n.inflight = inflight; }
            if let Some(healthy) = req.healthy { n.healthy = healthy; } else { n.healthy = true; }
            return true;
        }
        false
    }

    pub async fn mark_inflight(&self, node_id: &str, delta: i32) {
        let mut nodes = self.nodes.write().await;
        if let Some(n) = nodes.get_mut(node_id) {
            if delta < 0 {
                n.inflight = n.inflight.saturating_sub((-delta) as u32);
            } else {
                n.inflight = n.inflight.saturating_add(delta as u32);
            }
        }
    }

    pub async fn list_nodes(&self) -> Vec<NodeRecord> {
        let mut nodes = self.nodes.write().await;
        let now = now_ms();
        let ttl = self.heartbeat_ttl.as_millis() as u64;
        for n in nodes.values_mut() {
            if now.saturating_sub(n.last_seen_ms) > ttl {
                n.healthy = false;
            }
        }
        let mut out: Vec<NodeRecord> = nodes.values().cloned().collect();
        out.sort_by(|a,b| a.id.cmp(&b.id));
        out
    }

    pub async fn set_drained(&self, node_id: &str, drained: bool) -> bool {
        let mut nodes = self.nodes.write().await;
        if let Some(n) = nodes.get_mut(node_id) {
            n.drained = drained;
            return true;
        }
        false
    }

    pub async fn select_node(&self, session_id: Option<&str>) -> Option<NodeRecord> {
        self.select_node_excluding(session_id, &[], None).await
    }

    pub async fn select_node_excluding(
        &self,
        session_id: Option<&str>,
        exclude: &[String],
        model: Option<&str>,
    ) -> Option<NodeRecord> {
        let nodes = self.list_nodes().await;
        let now = crate::service::ServiceRegistry::now_unix();
        let mut eligible: Vec<NodeRecord> = nodes.into_iter()
            .filter(|n| n.healthy && !n.drained && n.can_execute && n.inflight < n.max_inflight)
            .filter(|n| !exclude.iter().any(|x| x == &n.id))
            .filter(|n| {
                if let Some(m) = model {
                    !n.disabled_models.get(m).map_or(false, |dm| dm.retry_after_unix > now)
                } else {
                    true
                }
            })
            .collect();
        if eligible.is_empty() { return None; }

        if *self.sticky_session.read().await {
            if let Some(sid) = session_id {
                let sticky = self.sticky.read().await;
                if let Some(node_id) = sticky.get(sid) {
                    if let Some(n) = eligible.iter().find(|n| &n.id == node_id) {
                        return Some(n.clone());
                    }
                }
            }
        }

        // least-inflight weighted: score = inflight / weight
        eligible.sort_by(|a,b| {
            let sa = (a.inflight as f64) / (a.weight.max(1) as f64);
            let sb = (b.inflight as f64) / (b.weight.max(1) as f64);
            sa.partial_cmp(&sb).unwrap_or(std::cmp::Ordering::Equal).then(a.id.cmp(&b.id))
        });
        let chosen = eligible.first().cloned();
        if let (Some(sid), Some(n)) = (session_id, chosen.as_ref()) {
            if *self.sticky_session.read().await {
                self.sticky.write().await.insert(sid.to_string(), n.id.clone());
            }
        }
        chosen
    }

    pub async fn status(&self) -> ClusterStatus {
        ClusterStatus {
            mode: self.mode.read().await.clone(),
            node_id: self.node_id.read().await.clone(),
            nodes: self.list_nodes().await,
            disabled_models: self.list_disabled_models().await,
        }
    }

    /// Record a model-disabled notice. Returns true if it extends/creates the entry.
    /// Also updates the origin node's `NodeRecord.disabled_models` so the master's
    /// routing can avoid nodes where the model is known disabled.
    pub async fn record_model_disabled(&self, notice: ModelDisabledNotice) -> bool {
        let key = notice.model.trim().to_lowercase();
        let mut map = self.disabled_models.write().await;
        let changed = match map.get(&key) {
            Some(existing) => notice.retry_after_unix > existing.retry_after_unix,
            None => true,
        };
        if changed {
            map.insert(key.clone(), notice.clone());
            // Also record on the origin node's NodeRecord so master routing skips it.
            if let Some(origin_id) = notice.origin_node_id {
                let mut nodes = self.nodes.write().await;
                if let Some(n) = nodes.get_mut(&origin_id) {
                    n.disabled_models.insert(key, QuotaDisabledModel {
                        model: notice.model.clone(),
                        provider_id: "opencode".to_string(),
                        disabled_at_unix: now_ms() / 1000,
                        retry_after_unix: notice.retry_after_unix,
                        reason: notice.reason.clone(),
                        last_seen_quota_at: now_ms() / 1000,
                        recheck_count: 0,
                        source: notice.reason.clone(),
                    });
                }
            }
        }
        changed
    }

    pub async fn list_disabled_models(&self) -> Vec<ModelDisabledNotice> {
        let now = now_ms() / 1000;
        let map = self.disabled_models.read().await;
        map.values().filter(|n| n.retry_after_unix > now).cloned().collect()
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn extract_session_id(headers: &HeaderMap, body: &serde_json::Value) -> Option<String> {
    if let Some(v) = headers.get("x-session-id").and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty()) {
        return Some(v.to_string());
    }
    if let Some(s) = body.get("session_id").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    if let Some(s) = body.get("user").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
        return Some(format!("user:{}", s));
    }
    None
}

pub fn is_loopback_url(url: &str) -> bool {
    url.contains("127.0.0.1") || url.contains("localhost") || url.contains("[::1]")
}

pub fn is_tailscale_url(url: &str) -> bool {
    // Accept tailscale IP range (100.x.y.z) or *.ts.net DNS names.
    let u = url.to_lowercase();
    if u.contains(".ts.net") { return true; }
    // crude but practical: look for //100.
    if let Some(rest) = u.split("//").nth(1) {
        let host = rest.split('/').next().unwrap_or(rest).split(':').next().unwrap_or(rest);
        if host.starts_with("100.") { return true; }
    }
    false
}



#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn selects_least_inflight_weighted() {
        let reg = ClusterRegistry::new("master".into(), "master".into(), false);
        reg.upsert_node(JoinRequest { id:"n1".into(), url:"http://n1:8780".into(), weight:1, max_inflight:8, tags:vec![], can_execute:true, version:None, mode:Some("node".into()) }).await;
        reg.upsert_node(JoinRequest { id:"n2".into(), url:"http://n2:8780".into(), weight:1, max_inflight:8, tags:vec![], can_execute:true, version:None, mode:Some("node".into()) }).await;
        reg.mark_inflight("n1", 3).await;
        let picked = reg.select_node(None).await.unwrap();
        assert_eq!(picked.id, "n2");
    }

    #[tokio::test]
    async fn drains_node_is_skipped() {
        let reg = ClusterRegistry::new("master".into(), "master".into(), false);
        reg.upsert_node(JoinRequest { id:"n1".into(), url:"http://n1:8780".into(), weight:1, max_inflight:8, tags:vec![], can_execute:true, version:None, mode:Some("node".into()) }).await;
        reg.upsert_node(JoinRequest { id:"n2".into(), url:"http://n2:8780".into(), weight:1, max_inflight:8, tags:vec![], can_execute:true, version:None, mode:Some("node".into()) }).await;
        reg.set_drained("n1", true).await;
        let picked = reg.select_node(None).await.unwrap();
        assert_eq!(picked.id, "n2");
    }

    #[tokio::test]
    async fn node_with_disabled_model_is_skipped() {
        let reg = ClusterRegistry::new("master".into(), "master".into(), false);
        reg.upsert_node(JoinRequest { id:"n1".into(), url:"http://n1:8780".into(), weight:1, max_inflight:8, tags:vec![], can_execute:true, version:None, mode:Some("node".into()) }).await;
        reg.upsert_node(JoinRequest { id:"n2".into(), url:"http://n2:8780".into(), weight:1, max_inflight:8, tags:vec![], can_execute:true, version:None, mode:Some("node".into()) }).await;

        let now = crate::service::ServiceRegistry::now_unix();
        reg.record_model_disabled(ModelDisabledNotice {
            model: "m1".into(),
            reason: "quota".into(),
            retry_after_unix: now + 3600,
            origin_node_id: Some("n1".into()),
        }).await;

        let picked = reg.select_node_excluding(None, &[], Some("m1")).await.unwrap();
        assert_eq!(picked.id, "n2");

        let picked_other = reg.select_node_excluding(None, &[], Some("m2")).await.unwrap();
        assert_eq!(picked_other.id, "n1"); // n1 has m1 disabled, not m2
    }

    #[tokio::test]
    async fn sticky_session_prefers_same_node() {
        let reg = ClusterRegistry::new("master".into(), "master".into(), true);
        reg.upsert_node(JoinRequest { id:"n1".into(), url:"http://n1:8780".into(), weight:1, max_inflight:8, tags:vec![], can_execute:true, version:None, mode:Some("node".into()) }).await;
        reg.upsert_node(JoinRequest { id:"n2".into(), url:"http://n2:8780".into(), weight:1, max_inflight:8, tags:vec![], can_execute:true, version:None, mode:Some("node".into()) }).await;
        let first = reg.select_node(Some("sess1")).await.unwrap();
        reg.mark_inflight(&first.id, 1).await;
        let second = reg.select_node(Some("sess1")).await.unwrap();
        assert_eq!(first.id, second.id);
    }

    #[test]
    fn sha256_hex_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn binary_updates_allowed_matrix() {
        let mut cfg = crate::config::Config::default();
        assert!(!binary_updates_allowed(&cfg), "no token + no opt-in must deny");
        cfg.cluster.join_token = Some("tok".into());
        assert!(binary_updates_allowed(&cfg), "token present allows by default");
        cfg.cluster.allow_binary_update = Some(false);
        assert!(!binary_updates_allowed(&cfg), "explicit deny wins over token");
        cfg.cluster.join_token = None;
        cfg.cluster.allow_binary_update = Some(true);
        assert!(binary_updates_allowed(&cfg), "explicit opt-in wins over missing token");
        cfg.cluster.allow_binary_update = None;
        cfg.cluster.node_auth_token = Some("tok2".into());
        assert!(binary_updates_allowed(&cfg), "node_auth_token also counts");
    }
}
// ---------- Master-push binary update ----------
//
// Flow: operator uploads the new binary to the MASTER endpoint
// (POST /internal/cluster/nodes/:id/update-binary); the master drains the
// node, waits for inflight==0, pushes the bytes to the node's
// POST /internal/cluster/update-binary, then verifies via the registry
// heartbeat that the node rejoined with the expected version before
// undraining it. Rollback mirrors this via the node's newest
// `<exe>.bak-<version>` backup.

/// Effective bearer token for cluster-internal calls (node_auth preferred).
pub fn cluster_bearer_token(cfg: &crate::config::Config) -> Option<String> {
    let pick = |o: &Option<String>| o.clone().filter(|s| !s.trim().is_empty());
    pick(&cfg.cluster.node_auth_token).or_else(|| pick(&cfg.cluster.join_token))
}

/// Whether this node accepts master-pushed binary updates. Explicit config
/// wins; by default updates require a configured cluster token so a
/// token-less (open) cluster can never be pushed binaries.
pub fn binary_updates_allowed(cfg: &crate::config::Config) -> bool {
    match cfg.cluster.allow_binary_update {
        Some(v) => v,
        None => cluster_bearer_token(cfg).is_some(),
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Binary path that updates replace. `AGENTGATE_BINARY_PATH` overrides the
/// running executable location (used by tests; also enables test mode where
/// the scheduled restart-exit is skipped).
pub fn binary_target_path() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("AGENTGATE_BINARY_PATH") {
        if !p.trim().is_empty() {
            return std::path::PathBuf::from(p);
        }
    }
    std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("agentgate"))
}

pub fn binary_update_test_mode() -> bool {
    std::env::var("AGENTGATE_BINARY_PATH").map(|v| !v.trim().is_empty()).unwrap_or(false)
}

#[derive(Debug, Clone)]
pub struct BinaryUpdateOutcome {
    /// "replaced" (unix, or windows when rename succeeded) | "staged"
    /// (windows: placed at `<exe>.new`, swapped by the launcher on next start)
    pub status: String,
    pub version: String,
    pub sha256: String,
    pub backup_path: Option<String>,
    pub restart_scheduled: bool,
}

async fn verify_binary_version(path: &std::path::Path, expected_version: &str) -> Result<(), String> {
    let out = tokio::time::timeout(
        Duration::from_secs(15),
        tokio::process::Command::new(path).arg("--version").output(),
    )
    .await
    .map_err(|_| "version check timed out".to_string())?
    .map_err(|e| format!("run staged binary: {e}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.status.success() && text.contains(expected_version) {
        Ok(())
    } else {
        Err(format!(
            "exit={} output={}",
            out.status,
            text.lines().next().unwrap_or("").trim()
        ))
    }
}

/// Schedule exit(75) so the service supervisor (systemd `Restart=on-failure`,
/// NSSM) relaunches the node with the new binary. Skipped in test mode.
fn schedule_restart_exit() -> bool {
    if binary_update_test_mode() {
        return false;
    }
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        std::process::exit(75);
    });
    true
}

async fn stage_and_swap(bytes: &[u8], version: &str) -> Result<BinaryUpdateOutcome, String> {
    let exe = binary_target_path();
    let dir = exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let staged_name = if cfg!(windows) {
        format!("agentgate.update-{}.exe", std::process::id())
    } else {
        format!(".agentgate.update-{}", std::process::id())
    };
    let staged = dir.join(&staged_name);
    tokio::fs::write(&staged, bytes)
        .await
        .map_err(|e| format!("write staged binary: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).await;
    }
    if let Err(e) = verify_binary_version(&staged, version).await {
        let _ = tokio::fs::remove_file(&staged).await;
        return Err(format!("staged binary version check failed (expected {version}): {e}"));
    }
    // Backup the currently-running binary before touching it.
    let stem = exe.file_stem().and_then(|s| s.to_str()).unwrap_or("agentgate").to_string();
    let backup = dir.join(format!("{stem}.bak-{}", env!("CARGO_PKG_VERSION")));
    let mut backup_path = None;
    if exe.exists() {
        tokio::fs::copy(&exe, &backup)
            .await
            .map_err(|e| format!("backup current binary: {e}"))?;
        backup_path = Some(backup.display().to_string());
    }
    let status = match tokio::fs::rename(&staged, &exe).await {
        Ok(()) => "replaced".to_string(),
        Err(_) => {
            // Windows: a running .exe cannot be overwritten. Stage as
            // `<exe>.new`; the launcher/service wrapper swaps it on next start.
            let staged_final = std::path::PathBuf::from(format!("{}.new", exe.display()));
            tokio::fs::rename(&staged, &staged_final)
                .await
                .map_err(|e| format!("stage binary as .new: {e}"))?;
            "staged".to_string()
        }
    };
    let restart_scheduled = schedule_restart_exit();
    Ok(BinaryUpdateOutcome {
        status,
        version: version.to_string(),
        sha256: sha256_hex(bytes),
        backup_path,
        restart_scheduled,
    })
}

/// Node-side update: verify caller-supplied sha256, stage, version-check,
/// backup, swap (or stage `.new` on Windows), schedule supervisor restart.
pub async fn perform_binary_update(
    bytes: &[u8],
    expected_version: &str,
    expected_sha256: &str,
) -> Result<BinaryUpdateOutcome, String> {
    if bytes.is_empty() {
        return Err("empty binary body".to_string());
    }
    if expected_version.trim().is_empty() {
        return Err("missing expected version".to_string());
    }
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(expected_sha256.trim()) {
        return Err(format!("sha256 mismatch: expected {expected_sha256}, got {actual}"));
    }
    stage_and_swap(bytes, expected_version).await
}

/// Node-side rollback: swap in the newest `<exe>.bak-<version>` backup
/// (version-verified the same way as an update).
pub async fn perform_binary_rollback() -> Result<BinaryUpdateOutcome, String> {
    let exe = binary_target_path();
    let dir = exe
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let stem = exe.file_stem().and_then(|s| s.to_str()).unwrap_or("agentgate").to_string();
    let prefix = format!("{stem}.bak-");
    let mut rd = tokio::fs::read_dir(&dir)
        .await
        .map_err(|e| format!("read binary dir: {e}"))?;
    let mut best: Option<(std::time::SystemTime, std::path::PathBuf, String)> = None;
    while let Ok(Some(entry)) = rd.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(ver) = name.strip_prefix(&prefix) {
            if let Ok(meta) = entry.metadata().await {
                if meta.is_file() {
                    let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    let cand = (mtime, entry.path(), ver.to_string());
                    if best.as_ref().map(|b| cand.0 > b.0).unwrap_or(true) {
                        best = Some(cand);
                    }
                }
            }
        }
    }
    let (_mtime, backup_file, backup_version) =
        best.ok_or_else(|| "no backup binary found next to the executable".to_string())?;
    let bytes = tokio::fs::read(&backup_file)
        .await
        .map_err(|e| format!("read backup binary: {e}"))?;
    stage_and_swap(&bytes, &backup_version).await
}

pub async fn node_join_loop(cfg: crate::config::Config, registry: Arc<ClusterRegistry>) {
    let master = match cfg.cluster.master_url.clone() { Some(v) if !v.trim().is_empty() => v, _ => {
        tracing::warn!("cluster mode=node but cluster.master_url is empty; join loop disabled");
        return;
    }};
    let join_token = cfg.cluster.join_token.clone().unwrap_or_default();
    let node_id = cfg.cluster.node_id.clone();
    let node_url = cfg.cluster.node_url.clone().unwrap_or_else(|| format!("http://127.0.0.1:{}", cfg.server.port));
    let client = reqwest::Client::new();
    loop {
        let req = JoinRequest {
            id: node_id.clone(),
            url: node_url.clone(),
            weight: 1,
            max_inflight: cfg.cluster.max_active_sessions.max(1),
            tags: vec!["node".into()],
            can_execute: true,
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            mode: Some("node".into()),
        };
        let mut rb = client.post(format!("{}/internal/cluster/join", master.trim_end_matches('/'))).json(&req);
        if !join_token.is_empty() { rb = rb.bearer_auth(&join_token); }
        match rb.send().await {
            Ok(resp) if resp.status().is_success() => {
                tracing::info!(event="cluster.node.joined", master=%master, node_id=%node_id, "joined master");
                // heartbeat loop
                loop {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    let hb = HeartbeatRequest { id: node_id.clone(), inflight: Some(registry.local_inflight()), healthy: Some(true) };
                    let mut hb_rb = client.post(format!("{}/internal/cluster/heartbeat", master.trim_end_matches('/'))).json(&hb);
                    if !join_token.is_empty() { hb_rb = hb_rb.bearer_auth(&join_token); }
                    match hb_rb.send().await {
                        Ok(r) if r.status().is_success() => {}
                        Ok(r) => { tracing::warn!(event="cluster.node.heartbeat_failed", status=%r.status()); break; }
                        Err(e) => { tracing::warn!(event="cluster.node.heartbeat_error", error=%e); break; }
                    }
                }
            }
            Ok(resp) => {
                tracing::warn!(event="cluster.node.join_failed", status=%resp.status(), master=%master);
            }
            Err(e) => {
                tracing::warn!(event="cluster.node.join_error", error=%e, master=%master);
            }
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}
