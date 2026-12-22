//! Engine status file for a control plane to read.
//!
//! With `MONITOR_STATUS_FILE` set, a task rewrites that file every
//! `MONITOR_STATUS_INTERVAL_SECS` (default 30) and right after each rules activation or
//! rejection. Each write goes to a temporary file in the same directory, which is then renamed
//! over the target, so a reader sees either the previous file or the new one, never a partial
//! write.
//!
//! The file reports the active rules version and any version that is failing to load, each
//! watched network's progress, and each active monitor's state. Monitor states use the control
//! plane's vocabulary: `active`, or `not_running` with a `reason` that is always present. Paused
//! monitors never reach the engine, so the engine never reports `paused`.
//!
//! # Freshness
//!
//! The engine makes no freshness promise beyond writing on schedule. `written_at` is the
//! engine's clock at the time of writing; a reader that wants to detect a stopped engine compares
//! it against its own clock (for example, treating a file older than three intervals as stale).
//!
//! # Requirements on the path
//!
//! The directory holding `MONITOR_STATUS_FILE` must be writable by the engine, and a rename
//! within it must replace the target atomically (POSIX `rename(2)` semantics, which local
//! filesystems and NFS provide). Each write creates its own temporary file beside the target,
//! named `<file>.<uuid>.tmp` and opened with exclusive create (a name that already exists is left
//! alone and a fresh one tried), so two writers sharing a target
//! (a misconfiguration, such as two engines given one path) never write into the same temporary
//! file. A reader then sees a complete file from one of them, never a torn one. A process killed
//! mid-write can leave its temporary file behind.
//!
//! # Redaction
//!
//! Every string in the file passes through [`redact_urls`] before it is written, so an RPC URL
//! carried by an error, a rejected `CURRENT` value or any other field is reduced to its scheme,
//! host and port.

use std::{
	collections::{BTreeMap, HashMap},
	path::{Path, PathBuf},
	sync::{Arc, Mutex},
	time::Duration,
};

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Notify};

use crate::{
	models::{BlockType, MonitorMatch, Network, ProcessedBlock},
	utils::logging::redact::redact_urls,
};

use super::reload::RuleSet;

/// Version of the status file layout.
pub const STATUS_SCHEMA: u32 = 1;

/// A network that has not finished a block for this many block times is reported stalled.
const STALL_BLOCKS: u32 = 10;

/// The shortest stall window, so fast chains are not reported stalled by a short hiccup.
const MIN_STALL: Duration = Duration::from_secs(60);

/// Status writer settings, from `MONITOR_STATUS_FILE` and `MONITOR_STATUS_INTERVAL_SECS`.
#[derive(Debug, Clone)]
pub struct StatusConfig {
	pub path: PathBuf,
	pub interval: Duration,
}

impl StatusConfig {
	/// Returns `None` (status file disabled) unless `MONITOR_STATUS_FILE` is set.
	pub fn from_env() -> Option<Self> {
		let path = std::env::var("MONITOR_STATUS_FILE")
			.ok()
			.filter(|p| !p.is_empty())?;
		let secs = std::env::var("MONITOR_STATUS_INTERVAL_SECS")
			.ok()
			.and_then(|v| v.parse::<u64>().ok())
			.filter(|v| *v > 0)
			.unwrap_or(30);
		Some(Self {
			path: PathBuf::from(path),
			interval: Duration::from_secs(secs),
		})
	}
}

/// A UTC time in RFC 3339 form with second precision, for example `2026-12-03T18:42:53Z`.
pub type Timestamp = String;

fn timestamp(at: DateTime<Utc>) -> Timestamp {
	at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The status file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusFile {
	pub schema: u32,
	pub written_at: Timestamp,
	pub started_at: Timestamp,
	pub engine_version: String,
	pub rules: RulesStatus,
	pub networks: BTreeMap<String, NetworkStatus>,
	pub monitors: Vec<MonitorStatus>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RulesStatus {
	pub active: ActiveRules,
	/// A published version that has not loaded; `null` when the published version is active
	pub failing: Option<FailingRules>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveRules {
	pub version: String,
	pub activated_at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FailingRules {
	pub version: String,
	pub error: String,
	pub attempts: u32,
	pub first_failed_at: Timestamp,
	pub last_failed_at: Timestamp,
	pub next_retry_at: Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkState {
	Watching,
	NotRunning,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetworkStatus {
	pub state: NetworkState,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub reason: Option<String>,
	pub last_block: Option<u64>,
	pub last_block_at: Option<Timestamp>,
}

/// A monitor's state. `NotRunning` always carries its reason, so the file never holds a bare
/// `not_running`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "reason", rename_all = "snake_case")]
pub enum MonitorState {
	Active,
	NotRunning(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorStatus {
	pub name: String,
	pub networks: Vec<String>,
	#[serde(flatten)]
	pub state: MonitorState,
	pub last_match_at: Option<Timestamp>,
}

#[derive(Debug, Clone, Default)]
struct NetworkHealth {
	block_time: Duration,
	watcher_error: Option<String>,
	last_block: Option<u64>,
	last_block_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
struct Failing {
	/// The raw version from `CURRENT`, kept private as the failure's identity so retries of the
	/// same version keep their first-failure time; redacted only when exported
	version: String,
	error: String,
	attempts: u32,
	first_failed_at: DateTime<Utc>,
	last_failed_at: DateTime<Utc>,
	next_retry_at: DateTime<Utc>,
}

#[derive(Debug)]
struct HealthState {
	started_at: DateTime<Utc>,
	activated_at: DateTime<Utc>,
	failing: Option<Failing>,
	networks: HashMap<String, NetworkHealth>,
	last_match: HashMap<String, DateTime<Utc>>,
}

/// Runtime health the status file is built from, shared by the block handler, the network
/// watchers and the reload task.
#[derive(Debug)]
pub struct EngineHealth {
	state: Mutex<HealthState>,
	changed: Notify,
}

impl EngineHealth {
	/// Health for a service that started at `started_at` watching `networks`.
	pub fn new(networks: &[Network], started_at: DateTime<Utc>) -> Arc<Self> {
		let networks = networks
			.iter()
			.map(|n| {
				let health = NetworkHealth {
					block_time: Duration::from_millis(n.block_time_ms),
					..Default::default()
				};
				(n.slug.clone(), health)
			})
			.collect();
		Arc::new(Self {
			state: Mutex::new(HealthState {
				started_at,
				activated_at: started_at,
				failing: None,
				networks,
				last_match: HashMap::new(),
			}),
			changed: Notify::new(),
		})
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, HealthState> {
		self.state.lock().unwrap_or_else(|e| e.into_inner())
	}

	/// Records that a network's client or watcher failed to start.
	///
	/// The reason is stored with URLs redacted, because client errors can
	/// carry an RPC URL whose path holds an API key.
	pub fn watcher_failed(&self, network_slug: &str, reason: impl AsRef<str>) {
		if let Some(network) = self.lock().networks.get_mut(network_slug) {
			network.watcher_error = Some(redact_urls(reason.as_ref()).into_owned());
		}
	}

	/// Records a finished block and the monitors that matched in it.
	pub fn block_processed(&self, block: &ProcessedBlock, at: DateTime<Utc>) {
		let mut state = self.lock();
		if let Some(network) = state.networks.get_mut(&block.network_slug) {
			// An older block comes from the recovery job and does not show the watcher is running
			if network.last_block.is_none_or(|b| block.block_number >= b) {
				network.last_block = Some(block.block_number);
				network.last_block_at = Some(at);
			}
		}
		for result in &block.processing_results {
			state
				.last_match
				.insert(match_monitor_name(result).to_string(), at);
		}
	}

	/// Records that a rules version became active.
	pub fn rules_activated(&self, at: DateTime<Utc>) {
		{
			let mut state = self.lock();
			state.activated_at = at;
			state.failing = None;
		}
		self.changed.notify_one();
	}

	/// Records that a published rules version failed to load. The error is
	/// stored with URLs redacted, as in [`EngineHealth::watcher_failed`].
	pub fn rules_failed(
		&self,
		version: &str,
		error: &str,
		attempts: u32,
		retry_in: Duration,
		at: DateTime<Utc>,
	) {
		{
			let mut state = self.lock();
			let first_failed_at = match &state.failing {
				Some(f) if f.version == version => f.first_failed_at,
				_ => at,
			};
			state.failing = Some(Failing {
				version: version.to_string(),
				error: redact_urls(error).into_owned(),
				attempts,
				first_failed_at,
				last_failed_at: at,
				next_retry_at: at
					+ chrono::Duration::from_std(retry_in).unwrap_or(chrono::Duration::zero()),
			});
		}
		self.changed.notify_one();
	}

	/// Records that the published version is the active one, so nothing is failing.
	///
	/// Signals the writer when this clears a recorded failure, so the cleared state is published
	/// without waiting for the next interval.
	pub fn rules_settled(&self) {
		let cleared = self.lock().failing.take().is_some();
		if cleared {
			self.changed.notify_one();
		}
	}

	/// Builds the status file from this health and the active rules.
	pub fn status<S>(&self, rules: &RuleSet<S>, now: DateTime<Utc>) -> StatusFile {
		let snapshot = rules.current();
		let state = self.lock();

		let networks: BTreeMap<String, NetworkStatus> = state
			.networks
			.iter()
			.map(|(slug, health)| {
				let reason = network_problem(health, state.started_at, now);
				let status = NetworkStatus {
					state: if reason.is_some() {
						NetworkState::NotRunning
					} else {
						NetworkState::Watching
					},
					reason,
					last_block: health.last_block,
					last_block_at: health.last_block_at.map(timestamp),
				};
				(slug.clone(), status)
			})
			.collect();

		let monitors = snapshot
			.monitors
			.iter()
			.map(|monitor| {
				let problems: Vec<String> = monitor
					.networks
					.iter()
					.filter_map(|slug| match networks.get(slug) {
						None => Some(format!("network {} is not watched", slug)),
						Some(n) => n
							.reason
							.as_ref()
							.map(|r| format!("network {}: {}", slug, r)),
					})
					.collect();
				MonitorStatus {
					name: monitor.name.clone(),
					networks: monitor.networks.clone(),
					state: if problems.is_empty() {
						MonitorState::Active
					} else {
						MonitorState::NotRunning(problems.join("; "))
					},
					last_match_at: state.last_match.get(&monitor.name).copied().map(timestamp),
				}
			})
			.collect();

		StatusFile {
			schema: STATUS_SCHEMA,
			written_at: timestamp(now),
			started_at: timestamp(state.started_at),
			engine_version: env!("CARGO_PKG_VERSION").to_string(),
			rules: RulesStatus {
				active: ActiveRules {
					version: snapshot.version.clone(),
					activated_at: timestamp(state.activated_at),
				},
				failing: state.failing.as_ref().map(|f| FailingRules {
					version: redact_urls(&f.version).into_owned(),
					error: f.error.clone(),
					attempts: f.attempts,
					first_failed_at: timestamp(f.first_failed_at),
					last_failed_at: timestamp(f.last_failed_at),
					next_retry_at: timestamp(f.next_retry_at),
				}),
			},
			networks,
			monitors,
		}
	}
}

fn match_monitor_name(result: &MonitorMatch) -> &str {
	match result {
		MonitorMatch::EVM(m) => &m.monitor.name,
		MonitorMatch::Stellar(m) => &m.monitor.name,
		MonitorMatch::Midnight(m) => &m.monitor.name,
		MonitorMatch::Solana(m) => &m.monitor.name,
	}
}

/// Why a network is not running, or `None` when it is.
fn network_problem(
	health: &NetworkHealth,
	started_at: DateTime<Utc>,
	now: DateTime<Utc>,
) -> Option<String> {
	if let Some(error) = &health.watcher_error {
		return Some(error.clone());
	}
	let window = health
		.block_time
		.saturating_mul(STALL_BLOCKS)
		.max(MIN_STALL);
	let since = health.last_block_at.unwrap_or(started_at);
	let idle = (now - since).to_std().unwrap_or_default();
	(idle > window).then(|| match health.last_block_at {
		Some(at) => format!("no block processed since {}", at.to_rfc3339()),
		None => format!(
			"no block processed since the engine started at {}",
			started_at.to_rfc3339()
		),
	})
}

/// Wraps a block handler so each block the monitors saw is recorded in `health`.
#[allow(clippy::type_complexity)]
pub fn observe_blocks<H>(
	handler: Arc<H>,
	health: Arc<EngineHealth>,
) -> Arc<impl Fn(BlockType, Network) -> BoxFuture<'static, ProcessedBlock> + Send + Sync>
where
	H: Fn(BlockType, Network) -> BoxFuture<'static, ProcessedBlock> + Send + Sync + 'static,
{
	Arc::new(
		move |block: BlockType, network: Network| -> BoxFuture<'static, ProcessedBlock> {
			let processing = handler(block, network);
			let health = health.clone();
			Box::pin(async move {
				let processed = processing.await;
				if !processed.filter_failed {
					health.block_processed(&processed, Utc::now());
				}
				processed
			})
		},
	)
}

/// Writes `status` to `path` through a temporary file of its own and a rename.
///
/// The serialized file is redacted as a whole, so no field can carry an RPC URL to disk. URLs stop
/// at a `"` or `\\`, so redaction never crosses a JSON string boundary.
pub async fn write_status(path: &Path, status: &StatusFile) -> std::io::Result<()> {
	write_status_via(path, status, || {
		let mut tmp = path.as_os_str().to_owned();
		tmp.push(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
		PathBuf::from(tmp)
	})
	.await
}

/// How many temporary names a write tries before giving up on collisions.
const TMP_ATTEMPTS: usize = 4;

/// [`write_status`] with the temporary names supplied by `next_tmp`.
///
/// A name that already exists belongs to another writer: it is skipped for a fresh one and never
/// touched. Only a temporary file this call created is removed, and only if the write or rename
/// fails.
async fn write_status_via(
	path: &Path,
	status: &StatusFile,
	mut next_tmp: impl FnMut() -> PathBuf,
) -> std::io::Result<()> {
	use tokio::io::AsyncWriteExt;

	let json = serde_json::to_string_pretty(status).map_err(std::io::Error::other)?;
	let body = redact_urls(&json);

	let mut attempt = 0;
	let (tmp, mut file) = loop {
		let tmp = next_tmp();
		match tokio::fs::OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(&tmp)
			.await
		{
			Ok(file) => break (tmp, file),
			Err(e)
				if e.kind() == std::io::ErrorKind::AlreadyExists && attempt + 1 < TMP_ATTEMPTS =>
			{
				attempt += 1;
			}
			Err(e) => return Err(e),
		}
	};

	let written = async {
		file.write_all(body.as_bytes()).await?;
		file.flush().await?;
		drop(file);
		tokio::fs::rename(&tmp, path).await
	}
	.await;
	if written.is_err() {
		let _ = tokio::fs::remove_file(&tmp).await;
	}
	written
}

/// Spawns the task that writes the status file on schedule and after each rules change.
pub fn spawn_status_writer<S: Send + Sync + 'static>(
	config: StatusConfig,
	health: Arc<EngineHealth>,
	rules: Arc<RuleSet<S>>,
	mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
	tracing::info!(
		path = %config.path.display(),
		interval_secs = config.interval.as_secs(),
		"Status file enabled"
	);
	tokio::spawn(async move {
		let mut last_error: Option<String> = None;
		loop {
			let status = health.status(&rules, Utc::now());
			match write_status(&config.path, &status).await {
				Ok(()) => last_error = None,
				Err(e) => {
					let error = e.to_string();
					// Report a failure once until it changes or a write succeeds
					if last_error.as_ref() != Some(&error) {
						tracing::error!(path = %config.path.display(), error = %error, "Failed to write status file");
						last_error = Some(error);
					}
				}
			}
			tokio::select! {
				_ = tokio::time::sleep(config.interval) => {}
				_ = health.changed.notified() => {}
				_ = shutdown_rx.changed() => break,
			}
		}
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		bootstrap::reload::RuleSnapshot,
		models::BlockChainType,
		utils::tests::builders::{evm::monitor::MonitorBuilder, network::NetworkBuilder},
	};

	fn network(slug: &str, block_time_ms: u64) -> Network {
		let mut network = NetworkBuilder::new()
			.slug(slug)
			.network_type(BlockChainType::EVM)
			.build();
		network.block_time_ms = block_time_ms;
		network
	}

	fn rules(monitors: Vec<(&str, Vec<&str>)>) -> Arc<RuleSet<()>> {
		RuleSet::new(RuleSnapshot {
			version: "v1".to_string(),
			monitors: monitors
				.into_iter()
				.map(|(name, networks)| {
					MonitorBuilder::new()
						.name(name)
						.networks(networks.into_iter().map(String::from).collect())
						.build()
				})
				.collect(),
			contract_specs: vec![],
			trigger_scripts: HashMap::new(),
			trigger_execution_service: Arc::new(()),
		})
	}

	fn block(slug: &str, number: u64) -> ProcessedBlock {
		ProcessedBlock {
			filter_failed: false,
			block_number: number,
			network_slug: slug.to_string(),
			processing_results: vec![],
		}
	}

	fn t(secs: i64) -> DateTime<Utc> {
		DateTime::from_timestamp(1_800_000_000 + secs, 0).unwrap()
	}

	#[test]
	fn monitors_on_progressing_networks_are_active() {
		let health = EngineHealth::new(&[network("eth", 12_000)], t(0));
		health.block_processed(&block("eth", 100), t(100));
		let status = health.status(&rules(vec![("m", vec!["eth"])]), t(110));

		assert_eq!(status.schema, STATUS_SCHEMA);
		assert_eq!(status.rules.active.version, "v1");
		assert_eq!(status.rules.failing, None);
		assert_eq!(status.networks["eth"].state, NetworkState::Watching);
		assert_eq!(status.networks["eth"].last_block, Some(100));
		assert_eq!(status.monitors[0].state, MonitorState::Active);
	}

	#[test]
	fn a_stalled_network_makes_its_monitors_not_running_with_a_reason() {
		let health = EngineHealth::new(&[network("eth", 12_000), network("base", 2_000)], t(0));
		health.block_processed(&block("eth", 100), t(10));
		health.block_processed(&block("base", 5), t(10));
		// Recovering an old block is not progress
		health.block_processed(&block("base", 4), t(90));
		// eth window: 10 x 12 s = 120 s; base window: max(10 x 2 s, 60 s) = 60 s
		let status = health.status(
			&rules(vec![
				("both", vec!["eth", "base"]),
				("eth_only", vec!["eth"]),
			]),
			t(100),
		);

		assert_eq!(status.networks["eth"].state, NetworkState::Watching);
		assert_eq!(status.networks["base"].state, NetworkState::NotRunning);
		let reason = format!(
			"network base: no block processed since {}",
			t(10).to_rfc3339()
		);
		assert_eq!(status.monitors[0].state, MonitorState::NotRunning(reason));
		assert_eq!(status.monitors[1].state, MonitorState::Active);
	}

	#[test]
	fn a_network_that_never_finished_a_block_is_measured_from_startup() {
		let health = EngineHealth::new(&[network("eth", 12_000)], t(0));
		assert_eq!(
			health.status(&rules(vec![]), t(119)).networks["eth"].state,
			NetworkState::Watching
		);
		let late = health.status(&rules(vec![]), t(121));
		assert!(late.networks["eth"]
			.reason
			.as_deref()
			.unwrap()
			.contains("since the engine started"));
	}

	#[test]
	fn a_failed_watcher_is_reported_on_its_monitors() {
		let health = EngineHealth::new(&[network("eth", 12_000)], t(0));
		health.watcher_failed("eth", "Failed to get EVM client: connection refused");
		let status = health.status(&rules(vec![("m", vec!["eth"])]), t(1));
		assert_eq!(
			status.monitors[0].state,
			MonitorState::NotRunning(
				"network eth: Failed to get EVM client: connection refused".to_string()
			)
		);
	}

	#[test]
	fn rpc_urls_in_stored_errors_are_redacted() {
		let health = EngineHealth::new(&[network("eth", 12_000)], t(0));
		health.watcher_failed(
			"eth",
			"Failed to get EVM client: error sending request for url (https://eth-mainnet.g.alchemy.com/v2/SECRETKEY)",
		);
		health.rules_failed(
			"v2",
			"script fetch failed: https://user:pass@rpc.example.com/v1/SECRETKEY?x=1",
			1,
			Duration::from_secs(5),
			t(1),
		);
		let status = health.status(&rules(vec![("m", vec!["eth"])]), t(2));
		let json = serde_json::to_string(&status).unwrap();
		assert!(!json.contains("SECRETKEY"), "{}", json);
		assert!(!json.contains("pass@"), "{}", json);
		assert_eq!(
			status.monitors[0].state,
			MonitorState::NotRunning(
				"network eth: Failed to get EVM client: error sending request for url (https://eth-mainnet.g.alchemy.com/<redacted>)"
					.to_string()
			)
		);
		assert_eq!(
			status.rules.failing.unwrap().error,
			"script fetch failed: https://rpc.example.com/<redacted>"
		);
	}

	#[test]
	fn a_monitor_on_an_unwatched_network_is_not_running() {
		let health = EngineHealth::new(&[network("eth", 12_000)], t(0));
		let status = health.status(&rules(vec![("m", vec!["base"])]), t(1));
		assert_eq!(
			status.monitors[0].state,
			MonitorState::NotRunning("network base is not watched".to_string())
		);
	}

	#[test]
	fn a_failing_version_is_reported_until_a_version_activates() {
		let health = EngineHealth::new(&[network("eth", 12_000)], t(0));
		let rules = rules(vec![]);
		health.rules_failed("v2", "monitors: bad file", 1, Duration::from_secs(5), t(10));
		health.rules_failed(
			"v2",
			"monitors: bad file",
			2,
			Duration::from_secs(10),
			t(15),
		);

		let failing = health.status(&rules, t(16)).rules.failing.unwrap();
		assert_eq!(failing.version, "v2");
		assert_eq!(failing.attempts, 2);
		assert_eq!(failing.first_failed_at, timestamp(t(10)));
		assert_eq!(failing.last_failed_at, timestamp(t(15)));
		assert_eq!(failing.next_retry_at, timestamp(t(25)));

		// A different failing version starts its own history
		health.rules_failed("v3", "bad", 1, Duration::from_secs(5), t(20));
		assert_eq!(
			health
				.status(&rules, t(21))
				.rules
				.failing
				.unwrap()
				.first_failed_at,
			timestamp(t(20))
		);

		health.rules_activated(t(30));
		let status = health.status(&rules, t(31));
		assert_eq!(status.rules.failing, None);
		assert_eq!(status.rules.active.activated_at, timestamp(t(30)));
	}

	#[test]
	fn an_empty_monitor_set_still_reports_rules_and_networks() {
		let health = EngineHealth::new(&[network("eth", 12_000)], t(0));
		let status = health.status(&rules(vec![]), t(1));
		assert!(status.monitors.is_empty());
		assert_eq!(status.networks.len(), 1);
		assert_eq!(status.rules.active.version, "v1");
	}

	#[test]
	fn not_running_always_serializes_with_its_reason_and_active_without_one() {
		let entry = |state| MonitorStatus {
			name: "m".to_string(),
			networks: vec!["eth".to_string()],
			state,
			last_match_at: None,
		};
		let active = serde_json::to_value(entry(MonitorState::Active)).unwrap();
		assert_eq!(active["state"], "active");
		assert!(active.get("reason").is_none());

		let down =
			serde_json::to_value(entry(MonitorState::NotRunning("network eth: x".into()))).unwrap();
		assert_eq!(down["state"], "not_running");
		assert_eq!(down["reason"], "network eth: x");

		// And a bare not_running cannot be read back
		let bare = serde_json::json!({"name": "m", "networks": [], "state": "not_running",
			"last_match_at": null});
		assert!(serde_json::from_value::<MonitorStatus>(bare).is_err());
	}

	#[tokio::test]
	async fn write_status_replaces_the_file_through_a_rename() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("STATUS.json");
		let health = EngineHealth::new(&[network("eth", 12_000)], t(0));
		let rules = rules(vec![("m", vec!["eth"])]);

		write_status(&path, &health.status(&rules, t(1)))
			.await
			.unwrap();
		rules.swap(RuleSnapshot {
			version: "v2".to_string(),
			monitors: vec![],
			contract_specs: vec![],
			trigger_scripts: HashMap::new(),
			trigger_execution_service: Arc::new(()),
		});
		write_status(&path, &health.status(&rules, t(2)))
			.await
			.unwrap();

		let read: StatusFile = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
		assert_eq!(read.rules.active.version, "v2");
		assert!(read.monitors.is_empty());
		let entries: Vec<_> = std::fs::read_dir(dir.path())
			.unwrap()
			.map(|e| e.unwrap().file_name())
			.collect();
		assert_eq!(entries, vec![std::ffi::OsString::from("STATUS.json")]);
	}

	#[tokio::test]
	async fn the_written_file_never_contains_an_rpc_key() {
		let key = "AlchemyKey0123456789abcdef";
		let url = format!("https://eth-mainnet.g.alchemy.com/v2/{}", key);
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("STATUS.json");
		let health = EngineHealth::new(&[network("eth", 12_000)], t(0));
		// A rejected CURRENT value, its error, a watcher error and a monitor name all carry it
		health.rules_failed(
			&url,
			&format!("{}: directory not found", url),
			1,
			Duration::from_secs(5),
			t(1),
		);
		health.watcher_failed("eth", format!("error sending request for url ({})", url));
		let rules = rules(vec![(url.as_str(), vec!["eth"])]);

		write_status(&path, &health.status(&rules, t(2)))
			.await
			.unwrap();

		let raw = std::fs::read_to_string(&path).unwrap();
		assert!(!raw.contains(key), "{}", raw);
		let read: StatusFile = serde_json::from_str(&raw).unwrap();
		assert_eq!(
			read.rules.failing.unwrap().version,
			"https://eth-mainnet.g.alchemy.com/<redacted>"
		);
	}

	#[tokio::test]
	async fn a_temporary_name_another_writer_holds_is_never_touched() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("STATUS.json");
		let taken = dir.path().join("STATUS.json.taken.tmp");
		let fresh = dir.path().join("STATUS.json.fresh.tmp");
		std::fs::write(&taken, "another writer's in-flight file").unwrap();
		let health = EngineHealth::new(&[network("eth", 12_000)], t(0));
		let status = health.status(&rules(vec![("m", vec!["eth"])]), t(1));

		// A collision moves on to a fresh name and leaves the held one as it was
		let mut names = [taken.clone(), fresh.clone()].into_iter();
		write_status_via(&path, &status, || names.next().unwrap())
			.await
			.unwrap();
		assert_eq!(
			std::fs::read_to_string(&taken).unwrap(),
			"another writer's in-flight file"
		);
		assert!(!fresh.exists());
		let read: StatusFile = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
		assert_eq!(read, status);

		// Colliding on every attempt fails the write without removing anything
		let err = write_status_via(&path, &status, || taken.clone())
			.await
			.unwrap_err();
		assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
		assert_eq!(
			std::fs::read_to_string(&taken).unwrap(),
			"another writer's in-flight file"
		);
	}

	#[test]
	fn retries_of_a_version_carrying_a_url_keep_the_first_failure_time() {
		let health = EngineHealth::new(&[], t(0));
		let version = "https://eth-mainnet.g.alchemy.com/v2/AlchemyKey0123";
		health.rules_failed(version, "bad", 1, Duration::from_secs(5), t(10));
		health.rules_failed(version, "bad", 2, Duration::from_secs(10), t(15));

		let failing = health.status(&rules(vec![]), t(16)).rules.failing.unwrap();
		assert_eq!(failing.attempts, 2);
		assert_eq!(failing.first_failed_at, timestamp(t(10)));
		assert_eq!(failing.last_failed_at, timestamp(t(15)));
		assert_eq!(
			failing.version,
			"https://eth-mainnet.g.alchemy.com/<redacted>"
		);
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
	async fn overlapping_writers_never_publish_a_torn_file() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("STATUS.json");
		let health = EngineHealth::new(&[network("eth", 12_000)], t(0));
		// Two different, sizeable views, as two engines sharing one path would write
		let names: Vec<String> = (0..400).map(|i| format!("monitor-{:04}", i)).collect();
		let big = rules(names.iter().map(|n| (n.as_str(), vec!["eth"])).collect());
		let small = rules(vec![("m", vec!["eth"])]);
		let views = [health.status(&big, t(1)), health.status(&small, t(1))];
		write_status(&path, &views[0]).await.unwrap();

		let writers: Vec<_> = (0..8)
			.map(|w| {
				let (path, view) = (path.clone(), views[w % 2].clone());
				tokio::spawn(async move {
					for _ in 0..25 {
						write_status(&path, &view).await.unwrap();
					}
				})
			})
			.collect();
		let reader = {
			let path = path.clone();
			tokio::spawn(async move {
				for _ in 0..200 {
					let raw = tokio::fs::read(&path).await.unwrap();
					let read: StatusFile = serde_json::from_slice(&raw).expect("a complete file");
					assert!(read.monitors.len() == 400 || read.monitors.len() == 1);
				}
			})
		};
		for w in writers {
			w.await.unwrap();
		}
		reader.await.unwrap();
		assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
	}

	#[tokio::test]
	async fn observe_blocks_records_progress_and_matches() {
		let health = EngineHealth::new(&[network("eth", 12_000)], t(0));
		let inner = Arc::new(
			|_block: BlockType, network: Network| -> BoxFuture<'static, ProcessedBlock> {
				Box::pin(async move {
					ProcessedBlock {
						filter_failed: false,
						block_number: 42,
						network_slug: network.slug,
						processing_results: vec![],
					}
				})
			},
		);
		let observed = observe_blocks(inner, health.clone());
		let evm_block = BlockType::EVM(Box::default());
		let processed = observed(evm_block, network("eth", 12_000)).await;
		assert_eq!(processed.block_number, 42);
		assert_eq!(
			health.status(&rules(vec![]), Utc::now()).networks["eth"].last_block,
			Some(42)
		);
	}

	#[tokio::test]
	async fn observe_blocks_ignores_a_block_the_monitors_never_saw() {
		let health = EngineHealth::new(&[network("eth", 12_000)], t(0));
		let inner = Arc::new(
			|_block: BlockType, _network: Network| -> BoxFuture<'static, ProcessedBlock> {
				Box::pin(async {
					ProcessedBlock {
						filter_failed: true,
						..block("eth", 42)
					}
				})
			},
		);
		observe_blocks(inner, health.clone())(
			BlockType::EVM(Box::default()),
			network("eth", 12_000),
		)
		.await;
		assert_eq!(
			health.status(&rules(vec![]), Utc::now()).networks["eth"].last_block,
			None
		);
	}
}
