//! On-device VPN Gate tunnel tests.
//!
//! The mirror's remote results say a node worked from a cloud host through
//! WARP; a local result says it works from this device through this device's
//! WARP underlay, which is the path the user actually takes. Local results
//! are stored only on this device, bound to the exact configuration that was
//! tested, and merged as a third source into the same verdict the remote
//! scheduled and sweep results use: the newest decisive result wins.
//!
//! One local failure marks the node failed. The exception is an environment
//! failure (the WARP underlay or the configuration download), which says
//! nothing about the node: it aborts the whole run without recording marks,
//! so a local network drop cannot condemn a page of healthy nodes.
use super::probe::{VpnProbeResult, VpnProbeStatus};
use super::*;
use futures::stream::{FuturesUnordered, StreamExt};
use std::future::Future;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Concurrent tunnel tests in one run.
pub const LOCAL_PROBE_CONCURRENCY: usize = 8;
/// Smallest configurable number of passing servers that stops a run.
pub const LOCAL_PROBE_TARGET_MIN: usize = 10;
/// Largest configurable number of passing servers that stops a run.
pub const LOCAL_PROBE_TARGET_MAX: usize = 100;
/// Step between configurable pass targets.
pub const LOCAL_PROBE_TARGET_STEP: usize = 10;
/// Default pass target, also used when a client does not specify one.
pub const LOCAL_PROBE_TARGET: usize = 30;
/// A run tests at most this many nodes, pass or fail. Skipped nodes (for
/// example UDP nodes in L4 mode) do not consume the budget.
pub const LOCAL_PROBE_MAX_TESTED: usize = 500;

/// Normalizes a requested pass target into 10..=100 in ten-server steps.
/// Zero means an older client omitted the field, so it keeps the default.
pub fn normalize_local_probe_target(requested: u32) -> usize {
    if requested == 0 {
        return LOCAL_PROBE_TARGET;
    }
    let clamped = (requested as usize).clamp(LOCAL_PROBE_TARGET_MIN, LOCAL_PROBE_TARGET_MAX);
    ((clamped / LOCAL_PROBE_TARGET_STEP) * LOCAL_PROBE_TARGET_STEP)
        .max(LOCAL_PROBE_TARGET_MIN)
}

/// Outcome of probing one node on this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalProbeOutcome {
    /// OpenVPN tunnel plus a certificate-validated empty HTTPS 204.
    Verified { https_ms: u64 },
    /// The tunnel or the HTTPS request through it failed. Recorded at once.
    Failed { stage: String },
    /// The node cannot be tested in the current mode; not a failure.
    Skipped { reason: String },
    /// The test environment failed (WARP underlay or configuration fetch).
    /// Aborts the run; never recorded against the node.
    Environment { stage: String },
}

impl LocalProbeOutcome {
    pub fn verified(https_ms: u64) -> Self {
        Self::Verified { https_ms }
    }
    pub fn failed(stage: &str) -> Self {
        Self::Failed {
            stage: stage.into(),
        }
    }
    pub fn skipped(reason: &str) -> Self {
        Self::Skipped {
            reason: reason.into(),
        }
    }
    pub fn environment(stage: &str) -> Self {
        Self::Environment {
            stage: stage.into(),
        }
    }
}

/// Live progress of one local probe run, published for the GUI to poll.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalProbeProgress {
    /// idle, checking_warp, running, complete, cancelled, or failed.
    pub stage: String,
    /// Nodes with a decisive local result in this run.
    pub tested: usize,
    /// Nodes that passed in this run.
    pub passed: usize,
    /// Passes that stop the run.
    pub target: usize,
    /// Candidates in the filtered list the run started from.
    pub total: usize,
    /// Nodes skipped as untestable in the current mode.
    pub skipped: usize,
    /// True when the whole candidate list was consumed below the target.
    pub exhausted: bool,
    /// Environment failure stage that aborted the run, when failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Passing node IDs in original list order.
    pub passed_ids: Vec<String>,
}

impl LocalProbeProgress {
    pub fn idle() -> Self {
        Self {
            stage: "idle".into(),
            target: LOCAL_PROBE_TARGET,
            ..Default::default()
        }
    }
    pub fn running(&self) -> bool {
        matches!(self.stage.as_str(), "checking_warp" | "running")
    }
}

/// Everything one run decided, in original list order.
#[derive(Debug, Default)]
pub struct LocalProbeRun {
    /// Decisive results to persist: verified and failed only.
    pub results: Vec<(ServerSummary, LocalProbeOutcome)>,
    /// Passing servers in original list order, at most the target.
    pub passed: Vec<ServerSummary>,
    pub tested: usize,
    pub skipped: usize,
    /// The candidate list ran out (or the tested cap hit) below target.
    pub exhausted: bool,
    pub cancelled: bool,
    /// Environment stage that aborted the run, if any.
    pub aborted: Option<String>,
}

/// Runs `execute` over `candidates` in list order with bounded concurrency.
///
/// Launching stops the moment `target` nodes have passed, `max_tested`
/// decisive results exist, an environment failure aborts the run, or the
/// caller cancels. Probes still in flight at that point are cancelled and
/// their results discarded, so the passing set is exactly the first
/// `target` passes by completion, presented in original list order.
#[expect(
    clippy::too_many_arguments,
    reason = "the scheduler takes its limits, cancellation, progress sink and executor explicitly"
)]
pub async fn run_local_probe<F, Fut>(
    candidates: Vec<ServerSummary>,
    concurrency: usize,
    target: usize,
    max_tested: usize,
    cancel: &CancellationToken,
    progress: &watch::Sender<LocalProbeProgress>,
    mut execute: F,
) -> LocalProbeRun
where
    F: FnMut(ServerSummary, CancellationToken) -> Fut,
    Fut: Future<Output = LocalProbeOutcome>,
{
    let total = candidates.len();
    let probe_cancel = cancel.child_token();
    let mut run = LocalProbeRun::default();
    let mut next = 0_usize;
    let mut passed: Vec<(usize, ServerSummary)> = Vec::new();
    let mut pending = FuturesUnordered::new();
    let publish = |run: &LocalProbeRun, passed: &[(usize, ServerSummary)], stage: &str| {
        let mut ordered: Vec<_> = passed.iter().collect();
        ordered.sort_by_key(|(index, _)| *index);
        progress.send_replace(LocalProbeProgress {
            stage: stage.into(),
            tested: run.tested,
            passed: passed.len(),
            target,
            total,
            skipped: run.skipped,
            exhausted: run.exhausted,
            error: run.aborted.clone(),
            passed_ids: ordered
                .into_iter()
                .map(|(_, server)| server.id.clone())
                .collect(),
        });
    };
    publish(&run, &passed, "running");
    loop {
        while passed.len() < target
            && run.tested + pending.len() < max_tested
            && pending.len() < concurrency.max(1)
            && next < total
            && run.aborted.is_none()
            && !cancel.is_cancelled()
        {
            let index = next;
            next += 1;
            let server = candidates[index].clone();
            let future = execute(server.clone(), probe_cancel.clone());
            pending.push(async move { (index, server, future.await) });
        }
        if pending.is_empty() {
            break;
        }
        let Some((index, server, outcome)) = pending.next().await else {
            break;
        };
        if cancel.is_cancelled() {
            run.cancelled = true;
            break;
        }
        match outcome {
            LocalProbeOutcome::Verified { .. } => {
                run.tested += 1;
                if passed.len() < target {
                    passed.push((index, server.clone()));
                }
                run.results.push((server, outcome));
            }
            LocalProbeOutcome::Failed { .. } => {
                run.tested += 1;
                run.results.push((server, outcome));
            }
            LocalProbeOutcome::Skipped { .. } => {
                run.skipped += 1;
            }
            LocalProbeOutcome::Environment { stage } => {
                run.aborted = Some(stage);
                break;
            }
        }
        publish(&run, &passed, "running");
        if passed.len() >= target || run.tested >= max_tested {
            break;
        }
    }
    // Whatever stopped the run, in-flight probes are cancelled and never
    // counted. Wait briefly for their cleanup so tunnels do not linger.
    probe_cancel.cancel();
    if !pending.is_empty() {
        let drain = async { while pending.next().await.is_some() {} };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), drain).await;
    }
    if cancel.is_cancelled() {
        run.cancelled = true;
    }
    run.exhausted = run.aborted.is_none()
        && !run.cancelled
        && passed.len() < target
        && (next >= total || run.tested >= max_tested);
    passed.sort_by_key(|(index, _)| *index);
    run.passed = passed.iter().map(|(_, server)| server.clone()).collect();
    let stage = if run.aborted.is_some() {
        "failed"
    } else if run.cancelled {
        "cancelled"
    } else {
        "complete"
    };
    publish(&run, &passed, stage);
    run
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredLocalProbe {
    config_sha256: String,
    status: VpnProbeStatus,
    stage: String,
    checked_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    https_ms: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LocalProbeStore {
    version: u32,
    results: BTreeMap<String, StoredLocalProbe>,
}

impl CatalogueStore {
    fn local_probe_path(&self) -> PathBuf {
        self.directory.join("local-probes.json")
    }

    /// Local results are display and ordering state. A missing or corrupt
    /// store reads as empty rather than hiding the directory or favorites.
    fn load_local_probes(&self) -> BTreeMap<String, StoredLocalProbe> {
        let Ok(bytes) = bounded_read(&self.local_probe_path(), MAX_DIRECTORY_BYTES) else {
            return BTreeMap::new();
        };
        let Ok(store) = serde_json::from_slice::<LocalProbeStore>(&bytes) else {
            return BTreeMap::new();
        };
        if store.version != 1 || store.results.len() > MAX_SERVERS {
            return BTreeMap::new();
        }
        store
            .results
            .into_iter()
            .filter(|(id, result)| {
                valid_id(id)
                    && valid_hash(&result.config_sha256)
                    && matches!(
                        result.status,
                        VpnProbeStatus::Verified | VpnProbeStatus::Failed
                    )
                    && pool::timestamp(&result.checked_at).is_ok()
            })
            .collect()
    }

    /// Persists one decisive local result. A newer run overwrites the mark;
    /// there is no automatic expiry.
    pub fn record_local_probe(
        &self,
        server: &ServerSummary,
        outcome: &LocalProbeOutcome,
    ) -> Result<(), DirectoryError> {
        let (status, stage, https_ms) = match outcome {
            LocalProbeOutcome::Verified { https_ms } => (
                VpnProbeStatus::Verified,
                "connected".to_owned(),
                Some(*https_ms),
            ),
            LocalProbeOutcome::Failed { stage } => (VpnProbeStatus::Failed, stage.clone(), None),
            // Skipped and environment outcomes never mark a node.
            _ => return Ok(()),
        };
        let _guard = favorites::STORE_WRITE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut results = self.load_local_probes();
        results.insert(
            server.id.clone(),
            StoredLocalProbe {
                config_sha256: server.config_sha256.clone(),
                status,
                stage,
                checked_at: crate::UtcTimestamp::now().to_rfc3339_millis(),
                https_ms,
            },
        );
        if results.len() > MAX_SERVERS {
            // Keep the newest marks; the pool itself holds at most this many.
            let mut by_age: Vec<_> = results
                .iter()
                .map(|(id, result)| (result.checked_at.clone(), id.clone()))
                .collect();
            by_age.sort();
            for (_, id) in by_age.into_iter().take(results.len() - MAX_SERVERS) {
                results.remove(&id);
            }
        }
        atomic_json(
            &self.local_probe_path(),
            &LocalProbeStore {
                version: 1,
                results,
            },
        )
    }

    /// Merges local results into summaries and recomputes the combined
    /// verdict from all three sources. A result recorded against another
    /// configuration is dropped, exactly like the mirror observations.
    pub fn apply_local_probes(&self, servers: &mut [ServerSummary]) {
        let results = self.load_local_probes();
        if results.is_empty() {
            return;
        }
        for server in servers {
            let Some(stored) = results
                .get(&server.id)
                .filter(|stored| stored.config_sha256 == server.config_sha256)
            else {
                continue;
            };
            let local = VpnProbeResult {
                status: stored.status,
                stage: stored.stage.clone(),
                checked_at: stored.checked_at.clone(),
                last_success_at: (stored.status == VpnProbeStatus::Verified)
                    .then(|| stored.checked_at.clone()),
                https_ms: stored.https_ms,
                attempts: None,
                successes: None,
            };
            let pool = server.pool.get_or_insert_with(|| PoolMetadata {
                first_seen_at: String::new(),
                last_seen_at: String::new(),
                present_in_latest_source: false,
                vpn_status: VpnProbeStatus::Unknown,
                vpn_checked_at: None,
                vpn_last_success_at: None,
                vpn_https_ms: None,
                scheduled_probe: None,
                sweep_probe: None,
                local_probe: None,
                in_pool: false,
            });
            // On this device, the local tunnel test is authoritative: a newer
            // remote mirror result must not contradict what this device saw.
            pool.vpn_status = local.status;
            pool.vpn_checked_at = Some(local.checked_at.clone());
            pool.vpn_last_success_at = local.last_success_at.clone();
            pool.vpn_https_ms = local.https_ms;
            pool.local_probe = Some(Box::new(local));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn server(index: usize) -> ServerSummary {
        ServerSummary {
            id: format!("v1:{index:064x}"),
            hostname: format!("node{index}"),
            ip: "8.8.8.8".parse().unwrap(),
            country_code: Some("JP".into()),
            country_name: None,
            score: Some(1000 - index as u64),
            ping_ms: None,
            speed_bps: None,
            num_vpn_sessions: None,
            config_sha256: format!("{index:064x}"),
            unsupported_reason: None,
            protocol: Some(NodeProtocol::Tcp),
            pool: None,
            favorite: None,
        }
    }

    fn candidates(count: usize) -> Vec<ServerSummary> {
        (0..count).map(server).collect()
    }

    #[tokio::test]
    async fn concurrency_is_bounded_at_eight() {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (progress, _) = watch::channel(LocalProbeProgress::idle());
        let run = run_local_probe(
            candidates(40),
            LOCAL_PROBE_CONCURRENCY,
            LOCAL_PROBE_TARGET,
            LOCAL_PROBE_MAX_TESTED,
            &CancellationToken::new(),
            &progress,
            |_, _| {
                let active = active.clone();
                let peak = peak.clone();
                async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    LocalProbeOutcome::failed("openvpn")
                }
            },
        )
        .await;
        assert_eq!(peak.load(Ordering::SeqCst), LOCAL_PROBE_CONCURRENCY);
        assert_eq!(run.tested, 40);
        assert!(run.exhausted);
    }

    #[test]
    fn configurable_target_is_clamped_and_stepped() {
        assert_eq!(normalize_local_probe_target(0), LOCAL_PROBE_TARGET);
        assert_eq!(normalize_local_probe_target(1), LOCAL_PROBE_TARGET_MIN);
        assert_eq!(normalize_local_probe_target(9), 10);
        assert_eq!(normalize_local_probe_target(10), 10);
        assert_eq!(normalize_local_probe_target(25), 20);
        assert_eq!(normalize_local_probe_target(30), 30);
        assert_eq!(normalize_local_probe_target(55), 50);
        assert_eq!(normalize_local_probe_target(100), LOCAL_PROBE_TARGET_MAX);
        assert_eq!(normalize_local_probe_target(500), LOCAL_PROBE_TARGET_MAX);
    }

    #[tokio::test]
    async fn custom_pass_targets_stop_the_run_at_the_boundary() {
        for target in [LOCAL_PROBE_TARGET_MIN, 60, LOCAL_PROBE_TARGET_MAX] {
            let (progress, receiver) = watch::channel(LocalProbeProgress::idle());
            let run = run_local_probe(
                candidates(400),
                LOCAL_PROBE_CONCURRENCY,
                target,
                LOCAL_PROBE_MAX_TESTED,
                &CancellationToken::new(),
                &progress,
                |server, _| async move {
                    let index: usize = server.hostname[4..].parse().unwrap();
                    if index.is_multiple_of(2) {
                        LocalProbeOutcome::verified(100)
                    } else {
                        LocalProbeOutcome::failed("https")
                    }
                },
            )
            .await;
            assert_eq!(run.passed.len(), target);
            let progress = receiver.borrow().clone();
            assert_eq!(progress.stage, "complete");
            assert_eq!(progress.target, target);
            assert_eq!(progress.passed, target);
            assert_eq!(progress.passed_ids.len(), target);
            assert!(!progress.exhausted);
        }
    }

    #[tokio::test]
    async fn stops_at_thirty_passes_in_list_order() {
        let (progress, receiver) = watch::channel(LocalProbeProgress::idle());
        let run = run_local_probe(
            candidates(200),
            LOCAL_PROBE_CONCURRENCY,
            LOCAL_PROBE_TARGET,
            LOCAL_PROBE_MAX_TESTED,
            &CancellationToken::new(),
            &progress,
            |server, _| async move {
                // Even nodes pass, odd nodes fail once and are marked failed.
                let index: usize = server.hostname[4..].parse().unwrap();
                if index.is_multiple_of(2) {
                    LocalProbeOutcome::verified(100)
                } else {
                    LocalProbeOutcome::failed("https")
                }
            },
        )
        .await;
        assert_eq!(run.passed.len(), 30);
        let ids: Vec<_> = run.passed.iter().map(|s| s.hostname.as_str()).collect();
        assert_eq!(ids.first(), Some(&"node0"));
        assert_eq!(ids.last(), Some(&"node58"));
        // Launching stopped once the thirtieth pass landed; a few in-flight
        // probes may have completed first but nothing beyond the window ran.
        assert!(run.tested <= 60 + LOCAL_PROBE_CONCURRENCY);
        let progress = receiver.borrow().clone();
        assert_eq!(progress.stage, "complete");
        assert_eq!(progress.passed, 30);
        assert_eq!(progress.passed_ids.len(), 30);
        assert!(!progress.exhausted);
    }

    #[tokio::test]
    async fn tested_cap_and_skips() {
        let (progress, _) = watch::channel(LocalProbeProgress::idle());
        let run = run_local_probe(
            candidates(900),
            LOCAL_PROBE_CONCURRENCY,
            LOCAL_PROBE_TARGET,
            LOCAL_PROBE_MAX_TESTED,
            &CancellationToken::new(),
            &progress,
            |server, _| async move {
                let index: usize = server.hostname[4..].parse().unwrap();
                if index.is_multiple_of(3) {
                    LocalProbeOutcome::skipped("udp_l4")
                } else {
                    LocalProbeOutcome::failed("openvpn")
                }
            },
        )
        .await;
        assert_eq!(run.tested, LOCAL_PROBE_MAX_TESTED);
        assert!(run.skipped > 0);
        assert!(run.exhausted);
        assert!(run.passed.is_empty());
    }

    #[tokio::test]
    async fn environment_failure_aborts_without_marks() {
        let (progress, receiver) = watch::channel(LocalProbeProgress::idle());
        let run = run_local_probe(
            candidates(100),
            LOCAL_PROBE_CONCURRENCY,
            LOCAL_PROBE_TARGET,
            LOCAL_PROBE_MAX_TESTED,
            &CancellationToken::new(),
            &progress,
            |server, _| async move {
                if server.hostname == "node3" {
                    LocalProbeOutcome::environment("warp")
                } else {
                    LocalProbeOutcome::failed("openvpn")
                }
            },
        )
        .await;
        assert_eq!(run.aborted.as_deref(), Some("warp"));
        assert!(
            run.results
                .iter()
                .all(|(server, _)| server.hostname != "node3")
        );
        assert_eq!(receiver.borrow().stage, "failed");
    }

    #[tokio::test]
    async fn cancellation_discards_in_flight() {
        let cancel = CancellationToken::new();
        let (progress, receiver) = watch::channel(LocalProbeProgress::idle());
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            trigger.cancel();
        });
        let run = run_local_probe(
            candidates(100),
            LOCAL_PROBE_CONCURRENCY,
            LOCAL_PROBE_TARGET,
            LOCAL_PROBE_MAX_TESTED,
            &cancel,
            &progress,
            |_, token| async move {
                tokio::select! {
                    _ = token.cancelled() => LocalProbeOutcome::failed("openvpn"),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {
                        LocalProbeOutcome::verified(50)
                    }
                }
            },
        )
        .await;
        assert!(run.cancelled);
        assert!(run.passed.len() < LOCAL_PROBE_TARGET);
        assert_eq!(receiver.borrow().stage, "cancelled");
    }

    #[test]
    fn local_results_persist_and_merge_by_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let store = CatalogueStore::new(directory.path());
        let mut node = server(7);
        store
            .record_local_probe(&node, &LocalProbeOutcome::verified(321))
            .unwrap();
        store
            .record_local_probe(&node, &LocalProbeOutcome::environment("warp"))
            .unwrap();
        let mut servers = vec![node.clone()];
        store.apply_local_probes(&mut servers);
        let pool = servers[0].pool.as_ref().unwrap();
        assert_eq!(pool.vpn_status, VpnProbeStatus::Verified);
        assert_eq!(pool.vpn_https_ms, Some(321));
        assert_eq!(pool.local_probe.as_ref().unwrap().stage, "connected");
        // A changed configuration invalidates the stored mark.
        node.config_sha256 = format!("{:064x}", 99);
        let mut servers = vec![node];
        store.apply_local_probes(&mut servers);
        assert!(servers[0].pool.is_none());
    }

    #[test]
    fn newest_decisive_result_wins_across_sources() {
        let directory = tempfile::tempdir().unwrap();
        let store = CatalogueStore::new(directory.path());
        let mut node = server(8);
        node.pool = Some(PoolMetadata {
            first_seen_at: "2026-09-13T01:00:00.000Z".into(),
            last_seen_at: "2026-09-13T01:00:00.000Z".into(),
            present_in_latest_source: true,
            vpn_status: VpnProbeStatus::Verified,
            vpn_checked_at: Some("2026-09-13T01:00:00.000Z".into()),
            vpn_last_success_at: Some("2026-09-13T01:00:00.000Z".into()),
            vpn_https_ms: Some(700),
            scheduled_probe: Some(Box::new(VpnProbeResult {
                status: VpnProbeStatus::Verified,
                stage: "connected".into(),
                checked_at: "2026-09-13T01:00:00.000Z".into(),
                last_success_at: Some("2026-09-13T01:00:00.000Z".into()),
                https_ms: Some(700),
                attempts: None,
                successes: None,
            })),
            sweep_probe: None,
            local_probe: None,
            in_pool: true,
        });
        // The local failure is recorded now, far newer than the mirror pass.
        store
            .record_local_probe(&node, &LocalProbeOutcome::failed("openvpn"))
            .unwrap();
        let mut servers = vec![node];
        store.apply_local_probes(&mut servers);
        let pool = servers[0].pool.as_ref().unwrap();
        assert_eq!(pool.vpn_status, VpnProbeStatus::Failed);
        assert_eq!(pool.local_probe.as_ref().unwrap().stage, "openvpn");
        assert!(pool.scheduled_probe.is_some());
    }
}
