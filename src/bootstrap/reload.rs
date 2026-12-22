//! Hot reload of the rule set without restarting the service.
//!
//! The rule set (active monitors, their contract specs, the trigger configs and the preloaded
//! trigger scripts) is held as one immutable [`RuleSnapshot`] behind a [`RuleSet`] pointer. The
//! block handler reads the current snapshot once per block, so a block in flight finishes on the
//! rules it started with and the next block uses whatever is current then. The trigger handler
//! runs a block's matches on the same snapshot that produced them.
//!
//! When `MONITOR_RELOAD_DIR` is set, a reload task polls `<dir>/CURRENT`, which names a snapshot
//! directory `<dir>/<version>/` holding `monitors/` and `triggers/` in the usual config layout.
//! A new version is loaded and fully validated (see [`load_snapshot`]) before it is swapped in.
//! A version that fails is logged and the service keeps running on the active snapshot. The
//! failed version is retried with backoff (the poll interval, doubling up to a minute), so a
//! directory that was not readable yet, or a contract spec fetch that failed transiently, still
//! activates once it loads; a version that keeps failing is reported again when the error changes
//! and otherwise every ten minutes. Publishing another version, or pointing `CURRENT` back at
//! the active one, drops the pending retry.
//!
//! What the service watches is fixed at startup ([`WatchScope`]): a snapshot that needs a network
//! the service does not watch, or a Solana address outside the running watcher's address filter,
//! is rejected rather than silently missing activity.
//! The service watches the networks of its boot monitors, or every configured network when it
//! boots with no active monitor (see [`super::networks_to_watch`]); in the latter case Solana
//! watchers fetch whole blocks, so no address filter applies.
//!
//! # Publishing
//!
//! Write the version directory completely first, then replace `CURRENT` atomically (write a
//! temporary file and rename it over `CURRENT`). Never change a version directory after
//! `CURRENT` has named it. The engine cannot tell a directory that is still being written from a
//! finished one: if `CURRENT` names a directory mid-write and the files present so far form a
//! valid rule set, that partial set activates. (A partial set that fails validation is retried
//! and activates once complete.)

use std::{
	collections::{HashMap, HashSet},
	path::{Path, PathBuf},
	sync::{Arc, Mutex, RwLock},
	time::{Duration, Instant},
};

use tokio::sync::watch;

use crate::{
	models::{AddressWithSpec, BlockChainType, ContractSpec, Monitor, Network, ScriptLanguage},
	repositories::{
		MonitorRepository, MonitorService, NetworkRepository, NetworkService, RepositoryError,
		TriggerRepository, TriggerService,
	},
	services::{
		blockchain::ClientPoolTrait,
		filter::{
			evm_abi_schemas, evm_helpers, evm_transaction_params, stellar_helpers,
			validate_evm_expression, validate_expression, EvmAbiItem,
		},
		notification::NotificationService,
		trigger::{TriggerExecutionService, TriggerExecutionServiceTrait},
	},
};

use super::{filter_active_monitors, get_contract_specs, status::EngineHealth};

/// Version label of the rule set loaded from the config directory at startup.
pub const BOOT_VERSION: &str = "boot";

/// One immutable, fully validated rule set.
pub struct RuleSnapshot<S> {
	/// Snapshot version (the `CURRENT` contents it was loaded from, or [`BOOT_VERSION`])
	pub version: String,
	/// Active (non-paused) monitors
	pub monitors: Vec<Monitor>,
	/// Contract specs for the monitors' addresses
	pub contract_specs: Vec<(String, ContractSpec)>,
	/// Preloaded trigger and trigger-condition scripts, keyed as `load_scripts` keys them
	pub trigger_scripts: HashMap<String, (ScriptLanguage, String)>,
	/// Trigger execution service holding this snapshot's trigger configs
	pub trigger_execution_service: Arc<S>,
}

type PinnedSnapshots<S> = HashMap<(String, u64), Arc<RuleSnapshot<S>>>;

/// The current rule snapshot behind an atomically swapped pointer.
pub struct RuleSet<S> {
	current: RwLock<Arc<RuleSnapshot<S>>>,
	/// Snapshots pinned by blocks whose matches have not reached the trigger handler yet
	in_flight: Mutex<PinnedSnapshots<S>>,
}

impl<S> RuleSet<S> {
	pub fn new(snapshot: RuleSnapshot<S>) -> Arc<Self> {
		Arc::new(Self {
			current: RwLock::new(Arc::new(snapshot)),
			in_flight: Mutex::new(HashMap::new()),
		})
	}

	/// The snapshot new blocks are processed with.
	pub fn current(&self) -> Arc<RuleSnapshot<S>> {
		self.current
			.read()
			.unwrap_or_else(|e| e.into_inner())
			.clone()
	}

	/// Replaces the current snapshot and returns the previous one.
	pub fn swap(&self, next: RuleSnapshot<S>) -> Arc<RuleSnapshot<S>> {
		let mut current = self.current.write().unwrap_or_else(|e| e.into_inner());
		std::mem::replace(&mut *current, Arc::new(next))
	}

	/// Records the snapshot a block's matches were produced with.
	pub(crate) fn pin(
		&self,
		network_slug: &str,
		block_number: u64,
		snapshot: Arc<RuleSnapshot<S>>,
	) {
		self.in_flight
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.insert((network_slug.to_string(), block_number), snapshot);
	}

	/// Takes the snapshot a block was processed with, or the current one if none was pinned.
	pub(crate) fn take_pinned(
		&self,
		network_slug: &str,
		block_number: u64,
	) -> Arc<RuleSnapshot<S>> {
		let pinned = self
			.in_flight
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.remove(&(network_slug.to_string(), block_number));
		pinned.unwrap_or_else(|| self.current())
	}
}

/// Reload task settings, from `MONITOR_RELOAD_DIR` and `MONITOR_RELOAD_INTERVAL_SECS`.
#[derive(Debug, Clone)]
pub struct ReloadConfig {
	pub dir: PathBuf,
	pub interval: Duration,
}

impl ReloadConfig {
	/// Returns `None` (reload disabled) unless `MONITOR_RELOAD_DIR` is set.
	pub fn from_env() -> Option<Self> {
		let dir = std::env::var("MONITOR_RELOAD_DIR").ok()?;
		let secs = std::env::var("MONITOR_RELOAD_INTERVAL_SECS")
			.ok()
			.and_then(|v| v.parse::<u64>().ok())
			.filter(|v| *v > 0)
			.unwrap_or(5);
		Some(Self {
			dir: PathBuf::from(dir),
			interval: Duration::from_secs(secs),
		})
	}
}

type DefaultTriggerExecutionService = TriggerExecutionService<TriggerRepository>;

/// What the running service watches. It is fixed at startup, so a snapshot must fit inside it.
#[derive(Debug, Clone, Default)]
pub struct WatchScope {
	/// Networks with a running block watcher
	pub networks: Vec<Network>,
	/// Solana networks whose watcher fetches only these addresses' transactions (the boot
	/// monitors' addresses), keyed by network slug. A Solana network that is absent here fetches
	/// whole blocks.
	pub solana_address_filters: HashMap<String, HashSet<String>>,
}

impl WatchScope {
	/// The scope a service started with: the watched networks, and for each Solana network, the
	/// address filter its watcher is created with (every address of the network's monitors, or no
	/// filter when they list none).
	pub fn new(network_monitors: &[(Network, Vec<Monitor>)]) -> Self {
		let mut solana_address_filters = HashMap::new();
		for (network, monitors) in network_monitors {
			if network.network_type != BlockChainType::Solana {
				continue;
			}
			let addresses: HashSet<String> = monitors
				.iter()
				.flat_map(|m| m.addresses.iter().map(|a| a.address.clone()))
				.collect();
			if !addresses.is_empty() {
				solana_address_filters.insert(network.slug.clone(), addresses);
			}
		}
		Self {
			networks: network_monitors.iter().map(|(n, _)| n.clone()).collect(),
			solana_address_filters,
		}
	}
}

/// Loads and validates the snapshot `<dir>/<version>/`.
///
/// Validation is everything a startup load checks (each monitor and trigger file, unique names,
/// unique trigger IDs, network and trigger references, signatures, script files), plus:
/// - every active monitor runs on a network this service watches;
/// - on a Solana network whose watcher fetches only some addresses, every monitored address is
///   one of them, since a transaction touching only another address is never fetched;
/// - every filter expression parses, and on EVM networks every condition names a parameter the
///   condition is evaluated with and compares it in a way its kind supports: transaction fields
///   always; event arguments from the ABI the monitor declares inline for each of its addresses;
///   function arguments from the first spec in the snapshot for each of its addresses (which may
///   be another monitor's). These are the ABIs the EVM filter decodes with at match time.
/// - on Stellar networks, a monitor with function or event conditions has a contract spec for
///   each of its addresses, since those conditions cannot be decoded without one.
pub async fn load_snapshot<P: ClientPoolTrait + 'static>(
	dir: &Path,
	version: &str,
	network_service: &NetworkService<NetworkRepository>,
	scope: &WatchScope,
	client_pool: &Arc<P>,
) -> Result<RuleSnapshot<DefaultTriggerExecutionService>, String> {
	if version.is_empty() || version.contains(['/', '\\']) || version.starts_with('.') {
		return Err(format!("invalid snapshot version {:?}", version));
	}
	let root = dir.join(version);

	let trigger_service =
		TriggerService::<TriggerRepository>::new_with_path(Some(&root.join("triggers")))
			.await
			.map_err(|e| format!("triggers: {}", error_chain(&e)))?;
	let monitor_service = MonitorService::<
		MonitorRepository<NetworkRepository, TriggerRepository>,
		NetworkRepository,
		TriggerRepository,
	>::new(
		Some(&root.join("monitors")),
		Some(network_service.clone()),
		Some(trigger_service.clone()),
	)
	.await
	.map_err(|e| format!("monitors: {}", error_chain(&e)))?;

	let monitors = filter_active_monitors(monitor_service.get_all());

	let watched: HashMap<&str, &Network> = scope
		.networks
		.iter()
		.map(|n| (n.slug.as_str(), n))
		.collect();
	let mut errors = Vec::new();
	for monitor in &monitors {
		for slug in &monitor.networks {
			if !watched.contains_key(slug.as_str()) {
				errors.push(format!(
					"monitor '{}' uses network '{}', which this service does not watch \
					 (networks are fixed at startup)",
					monitor.name, slug
				));
			}
			if let Some(fetched) = scope.solana_address_filters.get(slug) {
				for address in &monitor.addresses {
					// Exact match: base58 public keys are case-sensitive, and the RPC fetch uses
					// the exact key, so a key differing only in case is a different, unfetched key
					if !fetched.contains(&address.address) {
						errors.push(format!(
							"monitor '{}' watches Solana address '{}' on '{}', which the \
							 running watcher does not fetch (its address filter is fixed at \
							 startup)",
							monitor.name, address.address, slug
						));
					}
				}
			}
		}
	}
	if !errors.is_empty() {
		return Err(errors.join("; "));
	}

	let network_monitors = scope
		.networks
		.iter()
		.map(|network| {
			let on_network = monitors
				.iter()
				.filter(|m| m.networks.contains(&network.slug))
				.cloned()
				.collect::<Vec<_>>();
			(network.clone(), on_network)
		})
		.collect::<Vec<_>>();
	let contract_specs = get_contract_specs(client_pool, &network_monitors).await;

	for monitor in &monitors {
		let network_types: HashSet<BlockChainType> = monitor
			.networks
			.iter()
			.filter_map(|slug| watched.get(slug.as_str()).map(|n| n.network_type.clone()))
			.collect();
		errors.extend(check_expressions(monitor, &network_types, &contract_specs));
		if network_types.contains(&BlockChainType::Stellar) {
			errors.extend(check_stellar_specs(monitor, &contract_specs));
		}
	}
	if !errors.is_empty() {
		return Err(errors.join("; "));
	}

	let trigger_execution_service = Arc::new(TriggerExecutionService::new(
		trigger_service,
		NotificationService::new(),
	));
	let trigger_scripts = trigger_execution_service
		.load_scripts(&monitors)
		.await
		.map_err(|e| format!("trigger scripts: {}", e))?;

	Ok(RuleSnapshot {
		version: version.to_string(),
		monitors,
		contract_specs,
		trigger_scripts,
		trigger_execution_service,
	})
}

/// A repository error and its causes, outermost first, so a rejection names the file and the
/// reason. The repository error variants do not expose their context as `source()`, so the chain
/// is walked from the context.
fn error_chain(error: &RepositoryError) -> String {
	let mut text = error.to_string();
	let mut source: Option<&(dyn std::error::Error + 'static)> = match error {
		RepositoryError::ValidationError(context)
		| RepositoryError::LoadError(context)
		| RepositoryError::InternalError(context) => std::error::Error::source(context),
		RepositoryError::Other(e) => e.source(),
	};
	while let Some(cause) = source {
		let cause_text = cause.to_string();
		if !text.contains(&cause_text) {
			text.push_str(": ");
			text.push_str(&cause_text);
		}
		source = cause.source();
	}
	text
}

/// `(name, kind)` parameters an expression is evaluated against.
type ParamSchema = Vec<(String, String)>;

/// A contract address and the spec the filter decodes it with.
type AddressAbi<'a> = (&'a str, &'a ContractSpec);

/// A contract address (empty for transaction fields) and the parameters of one ABI item.
type AddressSchema = (String, ParamSchema);

/// Checks a monitor's filter expressions: each must parse, and on EVM networks each condition is
/// checked against the parameters it will be evaluated with, where those are known.
fn check_expressions(
	monitor: &Monitor,
	network_types: &HashSet<BlockChainType>,
	contract_specs: &[(String, ContractSpec)],
) -> Vec<String> {
	let evm = network_types.contains(&BlockChainType::EVM);

	// The ABIs the EVM filter decodes with, resolved the way it resolves them at match time. The
	// filter takes the first of this monitor's entries for an address (`are_same_address`), so a
	// later entry repeating that address is never consulted, even when the first has no spec.
	// - events: the spec declared inline on that first entry (another monitor's spec for the same
	//   address is never used);
	// - functions: the first entry for that address in the snapshot-wide spec list, which may come
	//   from another monitor that shares the address.
	let (event_abis, function_abis): (Vec<AddressAbi>, Vec<AddressAbi>) = if evm {
		let mut first_entries: Vec<&AddressWithSpec> = Vec::new();
		for a in &monitor.addresses {
			if !first_entries
				.iter()
				.any(|f| evm_helpers::are_same_address(&f.address, &a.address))
			{
				first_entries.push(a);
			}
		}
		let events = first_entries
			.iter()
			.filter_map(|a| a.contract_spec.as_ref().map(|s| (a.address.as_str(), s)))
			.collect();
		let functions = first_entries
			.iter()
			.filter_map(|a| {
				contract_specs
					.iter()
					.find(|(address, _)| evm_helpers::are_same_address(address, &a.address))
					.map(|(_, spec)| (a.address.as_str(), spec))
			})
			.collect();
		(events, functions)
	} else {
		(Vec::new(), Vec::new())
	};

	let conditions = &monitor.match_conditions;
	// Each expression with the schemas it is evaluated against: one per contract whose ABI defines
	// its signature, or none when the schema is unknown
	let mut checks: Vec<(&str, &str, Vec<AddressSchema>)> = Vec::new();
	for c in &conditions.events {
		if let Some(expr) = c.expression.as_deref() {
			let schemas = evm_abi_schemas(&event_abis, EvmAbiItem::Event, &c.signature);
			checks.push((expr, "the ABI this monitor declares for", schemas));
		}
	}
	for c in &conditions.functions {
		if let Some(expr) = c.expression.as_deref() {
			let schemas = evm_abi_schemas(&function_abis, EvmAbiItem::Function, &c.signature);
			checks.push((expr, "the ABI the engine decodes calls to", schemas));
		}
	}
	for c in &conditions.transactions {
		if let Some(expr) = c.expression.as_deref() {
			let schemas = if evm {
				vec![(String::new(), evm_transaction_params())]
			} else {
				Vec::new()
			};
			checks.push((expr, "", schemas));
		}
	}

	let mut errors = Vec::new();
	for (expr, abi_label, schemas) in checks {
		let invalid = |e: String| {
			format!(
				"monitor '{}' has an invalid expression '{}': {}",
				monitor.name, expr, e
			)
		};
		// Grammar first, so a syntax error is reported once and not as an ABI mismatch
		if let Err(e) = validate_expression(expr) {
			errors.push(invalid(e));
			continue;
		}
		// Schema unknown (not EVM, or no ABI defines the signature): grammar only. Otherwise the
		// expression runs against whichever contract emitted the log or received the call, so it
		// must be valid for every one of them.
		for (address, params) in &schemas {
			if let Err(e) = validate_evm_expression(expr, params) {
				errors.push(invalid(if address.is_empty() {
					e
				} else {
					format!("{} (in {} {})", e, abi_label, address)
				}));
				break;
			}
		}
	}
	errors
}

/// A Stellar monitor with function or event conditions needs a contract spec for each address to
/// decode them. Startup tolerates a spec that cannot be fetched; a reload rejects it, so a
/// snapshot never activates conditions that cannot match.
fn check_stellar_specs(
	monitor: &Monitor,
	contract_specs: &[(String, ContractSpec)],
) -> Vec<String> {
	let conditions = &monitor.match_conditions;
	if conditions.functions.is_empty() && conditions.events.is_empty() {
		return Vec::new();
	}
	let with_specs: HashSet<String> = contract_specs
		.iter()
		.filter(|(_, spec)| matches!(spec, ContractSpec::Stellar(_)))
		.map(|(address, _)| stellar_helpers::normalize_address(address))
		.collect();
	monitor
		.addresses
		.iter()
		.filter(|a| !with_specs.contains(&stellar_helpers::normalize_address(&a.address)))
		.map(|a| {
			format!(
				"monitor '{}' has function or event conditions but no contract spec for Stellar \
				 address '{}' (not in the monitor and could not be fetched)",
				monitor.name, a.address
			)
		})
		.collect()
}

/// First wait before retrying a version that failed to load is the poll interval; each further
/// failure doubles it, up to this.
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(60);

/// A version that keeps failing with the same error is reported at most this often.
const REPORT_EVERY: Duration = Duration::from_secs(600);

/// A published version that has not loaded yet.
struct Pending {
	version: String,
	attempts: u32,
	next_attempt: Instant,
	last_error: String,
	last_reported: Instant,
}

/// What one poll did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PollOutcome {
	/// `CURRENT` was read and is empty or names the active version; any pending retry is
	/// discarded
	Idle,
	/// `CURRENT` is missing or could not be read. Nothing is known about what is published, so a
	/// pending retry (and its reported failure) is kept
	Unread,
	/// The published version failed before; its next attempt is not due yet
	Waiting,
	/// The published version loaded and is now active
	Activated { version: String, previous: String },
	/// The published version failed to load; it is retried after `retry_in`
	Failed {
		version: String,
		attempts: u32,
		retry_in: Duration,
		error: String,
		/// Whether this failure should be reported (first failure, a changed error, or the
		/// first failure after [`REPORT_EVERY`])
		report: bool,
	},
}

/// The reload state machine: reads `CURRENT`, loads a newly published version, and retries a
/// version that failed (a directory not yet readable, a transient RPC error) with bounded
/// backoff. Publishing a different version, or pointing `CURRENT` back at the active one,
/// discards the pending retry.
pub(crate) struct ReloadPoller {
	pointer: PathBuf,
	interval: Duration,
	pending: Option<Pending>,
}

impl ReloadPoller {
	pub(crate) fn new(dir: &Path, interval: Duration) -> Self {
		Self {
			pointer: dir.join("CURRENT"),
			interval,
			pending: None,
		}
	}

	pub(crate) async fn poll<S, F, Fut>(
		&mut self,
		now: Instant,
		rules: &RuleSet<S>,
		load: F,
	) -> PollOutcome
	where
		F: FnOnce(String) -> Fut,
		Fut: std::future::Future<Output = Result<RuleSnapshot<S>, String>>,
	{
		let version = match tokio::fs::read_to_string(&self.pointer).await {
			Ok(v) => v.trim().to_string(),
			Err(e) => {
				if e.kind() != std::io::ErrorKind::NotFound {
					tracing::warn!(path = %self.pointer.display(), error = %e, "Failed to read rules pointer");
				}
				return PollOutcome::Unread;
			}
		};
		let active = rules.current().version.clone();
		if version.is_empty() || version == active {
			self.pending = None;
			return PollOutcome::Idle;
		}
		if self.pending.as_ref().is_some_and(|p| p.version != version) {
			self.pending = None;
		}
		if self.pending.as_ref().is_some_and(|p| now < p.next_attempt) {
			return PollOutcome::Waiting;
		}

		match load(version.clone()).await {
			Ok(snapshot) => {
				self.pending = None;
				let previous = rules.swap(snapshot);
				PollOutcome::Activated {
					version,
					previous: previous.version.clone(),
				}
			}
			Err(error) => {
				let (attempts, report) = match &self.pending {
					Some(p) => (
						p.attempts + 1,
						p.last_error != error
							|| now.duration_since(p.last_reported) >= REPORT_EVERY,
					),
					None => (1, true),
				};
				let retry_in = self
					.interval
					.saturating_mul(1u32 << (attempts - 1).min(16))
					.min(MAX_RETRY_BACKOFF);
				let last_reported = match (&self.pending, report) {
					(Some(p), false) => p.last_reported,
					_ => now,
				};
				self.pending = Some(Pending {
					version: version.clone(),
					attempts,
					next_attempt: now + retry_in,
					last_error: error.clone(),
					last_reported,
				});
				PollOutcome::Failed {
					version,
					attempts,
					retry_in,
					error,
					report,
				}
			}
		}
	}
}

/// Records a poll outcome in the engine health. Only a confirmed return to the active version
/// ([`PollOutcome::Idle`]) settles a recorded failure; an unreadable pointer leaves it in place.
pub(crate) fn record_health(
	health: &EngineHealth,
	outcome: &PollOutcome,
	at: chrono::DateTime<chrono::Utc>,
) {
	match outcome {
		PollOutcome::Idle => health.rules_settled(),
		PollOutcome::Unread | PollOutcome::Waiting => {}
		PollOutcome::Activated { .. } => health.rules_activated(at),
		PollOutcome::Failed {
			version,
			attempts,
			retry_in,
			error,
			..
		} => health.rules_failed(version, error, *attempts, *retry_in, at),
	}
}

/// Spawns the task that watches `<dir>/CURRENT` and swaps in each new valid snapshot.
pub fn spawn_reload_task<P: ClientPoolTrait + 'static>(
	config: ReloadConfig,
	rules: Arc<RuleSet<DefaultTriggerExecutionService>>,
	network_service: NetworkService<NetworkRepository>,
	scope: WatchScope,
	client_pool: Arc<P>,
	health: Option<Arc<EngineHealth>>,
	mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
	tracing::info!(
		dir = %config.dir.display(),
		interval_secs = config.interval.as_secs(),
		"Rule reload enabled"
	);
	tokio::spawn(async move {
		let mut poller = ReloadPoller::new(&config.dir, config.interval);
		loop {
			tokio::select! {
				_ = tokio::time::sleep(config.interval) => {}
				_ = shutdown_rx.changed() => break,
			}

			let outcome = poller
				.poll(Instant::now(), &rules, |version| {
					let (dir, network_service, scope, client_pool) =
						(&config.dir, &network_service, &scope, &client_pool);
					async move {
						load_snapshot(dir, &version, network_service, scope, client_pool).await
					}
				})
				.await;
			if let Some(health) = &health {
				record_health(health, &outcome, chrono::Utc::now());
			}
			match outcome {
				PollOutcome::Idle | PollOutcome::Unread | PollOutcome::Waiting => {}
				PollOutcome::Activated { version, previous } => {
					tracing::info!(
						version = %version,
						previous = %previous,
						monitors = rules.current().monitors.len(),
						"Rules snapshot activated; blocks processed from now on use it"
					);
				}
				PollOutcome::Failed {
					version,
					attempts,
					retry_in,
					error,
					report,
				} => {
					let active = rules.current().version.clone();
					if report {
						tracing::error!(
							version = %version,
							active = %active,
							attempts,
							retry_in_secs = retry_in.as_secs(),
							error = %error,
							"Rules snapshot rejected; still running on the active snapshot"
						);
					} else {
						tracing::debug!(
							version = %version,
							attempts,
							retry_in_secs = retry_in.as_secs(),
							"Rules snapshot still failing"
						);
					}
				}
			}
		}
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		models::BlockChainType, services::blockchain::ClientPool,
		utils::tests::builders::network::NetworkBuilder,
	};

	fn snapshot(version: &str) -> RuleSnapshot<()> {
		RuleSnapshot {
			version: version.to_string(),
			monitors: vec![],
			contract_specs: vec![],
			trigger_scripts: HashMap::new(),
			trigger_execution_service: Arc::new(()),
		}
	}

	#[test]
	fn swap_replaces_current_and_keeps_pinned_blocks_on_their_snapshot() {
		let rules = RuleSet::new(snapshot("v1"));
		rules.pin("eth", 10, rules.current());
		let previous = rules.swap(snapshot("v2"));
		assert_eq!(previous.version, "v1");
		assert_eq!(rules.current().version, "v2");
		// Block 10 started on v1, so its triggers run on v1
		assert_eq!(rules.take_pinned("eth", 10).version, "v1");
		// Taken once; anything unpinned uses the current snapshot
		assert_eq!(rules.take_pinned("eth", 10).version, "v2");
		assert_eq!(rules.take_pinned("eth", 11).version, "v2");
	}

	fn monitor_json(name: &str, network: &str, expression: &str) -> String {
		serde_json::json!({
			"name": name,
			"paused": false,
			"networks": [network],
			"addresses": [{"address": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"}],
			"match_conditions": {
				"events": [{"signature": "Transfer(address,address,uint256)", "expression": expression}],
				"functions": [],
				"transactions": []
			},
			"trigger_conditions": [],
			"triggers": ["notify"]
		})
		.to_string()
	}

	/// Writes `<dir>/<version>/{monitors,triggers}` with one monitor and one script trigger.
	fn write_snapshot(dir: &Path, version: &str, monitor: &str) {
		let root = dir.join(version);
		std::fs::create_dir_all(root.join("monitors")).unwrap();
		std::fs::create_dir_all(root.join("triggers")).unwrap();
		let script = root.join("triggers/notify.py");
		std::fs::write(&script, "print(True)\n").unwrap();
		std::fs::write(root.join("monitors/m.json"), monitor).unwrap();
		let trigger = serde_json::json!({
			"notify": {
				"name": "notify",
				"trigger_type": "script",
				"config": {"language": "Python", "script_path": script, "timeout_ms": 1000}
			}
		});
		std::fs::write(root.join("triggers/notify.json"), trigger.to_string()).unwrap();
	}

	fn network(slug: &str, network_type: BlockChainType) -> Network {
		NetworkBuilder::new()
			.name(slug)
			.slug(slug)
			.network_type(network_type)
			.build()
	}

	/// Loads `<dir>/<version>` with `known` as the configured networks and `scope` as what the
	/// service watches.
	async fn load_in(
		dir: &Path,
		version: &str,
		known: &[Network],
		scope: WatchScope,
	) -> Result<RuleSnapshot<DefaultTriggerExecutionService>, String> {
		let network_service = NetworkService::new_with_repository(NetworkRepository {
			networks: known.iter().map(|n| (n.slug.clone(), n.clone())).collect(),
		})
		.unwrap();
		load_snapshot(
			dir,
			version,
			&network_service,
			&scope,
			&Arc::new(ClientPool::new()),
		)
		.await
	}

	/// Loads with ethereum_mainnet watched and base_mainnet configured but unwatched.
	async fn load(
		dir: &Path,
		version: &str,
	) -> Result<RuleSnapshot<DefaultTriggerExecutionService>, String> {
		let ethereum = network("ethereum_mainnet", BlockChainType::EVM);
		let base = network("base_mainnet", BlockChainType::EVM);
		let scope = WatchScope {
			networks: vec![ethereum.clone()],
			..Default::default()
		};
		load_in(dir, version, &[ethereum, base], scope).await
	}

	#[tokio::test]
	async fn loads_a_valid_snapshot() {
		let dir = tempfile::tempdir().unwrap();
		write_snapshot(
			dir.path(),
			"v2",
			&monitor_json("m", "ethereum_mainnet", "value >= 1"),
		);
		let snapshot = load(dir.path(), "v2").await.unwrap();
		assert_eq!(snapshot.version, "v2");
		assert_eq!(snapshot.monitors.len(), 1);
		assert_eq!(snapshot.trigger_scripts.len(), 1);
	}

	#[tokio::test]
	async fn rejects_a_malformed_monitor_file() {
		let dir = tempfile::tempdir().unwrap();
		write_snapshot(dir.path(), "v3", "{ not json");
		let err = load(dir.path(), "v3").await.err().unwrap();
		assert!(err.starts_with("monitors:"), "{}", err);
	}

	#[tokio::test]
	async fn rejects_an_unparseable_expression() {
		let dir = tempfile::tempdir().unwrap();
		write_snapshot(
			dir.path(),
			"v3",
			&monitor_json("m", "ethereum_mainnet", "value >=="),
		);
		let err = load(dir.path(), "v3").await.err().unwrap();
		assert!(err.contains("invalid expression"), "{}", err);
	}

	#[tokio::test]
	async fn rejects_a_network_the_service_does_not_watch() {
		let dir = tempfile::tempdir().unwrap();
		write_snapshot(
			dir.path(),
			"v3",
			&monitor_json("m", "base_mainnet", "value >= 1"),
		);
		let err = load(dir.path(), "v3").await.err().unwrap();
		assert!(err.contains("does not watch"), "{}", err);
	}

	#[tokio::test]
	async fn rejects_a_version_that_escapes_the_reload_dir() {
		let dir = tempfile::tempdir().unwrap();
		let err = load(dir.path(), "../etc").await.err().unwrap();
		assert!(err.contains("invalid snapshot version"), "{}", err);
	}

	const USDC: &str = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";

	fn transfer_abi() -> serde_json::Value {
		serde_json::json!([{
			"type": "event", "name": "Transfer", "anonymous": false, "inputs": [
				{"name": "from", "type": "address", "indexed": true},
				{"name": "to", "type": "address", "indexed": true},
				{"name": "value", "type": "uint256", "indexed": false}
			]
		}])
	}

	/// An EVM monitor on ethereum_mainnet with the given address entry and conditions.
	fn evm_monitor(address: serde_json::Value, conditions: serde_json::Value) -> String {
		serde_json::json!({
			"name": "m",
			"paused": false,
			"networks": ["ethereum_mainnet"],
			"addresses": [address],
			"match_conditions": conditions,
			"trigger_conditions": [],
			"triggers": ["notify"]
		})
		.to_string()
	}

	#[tokio::test]
	async fn rejects_a_transaction_expression_naming_an_unknown_field() {
		let dir = tempfile::tempdir().unwrap();
		let monitor = evm_monitor(
			serde_json::json!({"address": USDC}),
			serde_json::json!({"events": [], "functions": [],
				"transactions": [{"status": "Success", "expression": "valu >= 1"}]}),
		);
		write_snapshot(dir.path(), "v3", &monitor);
		let err = load(dir.path(), "v3").await.err().unwrap();
		assert!(err.contains("unknown parameter 'valu'"), "{}", err);
	}

	#[tokio::test]
	async fn checks_event_arguments_against_the_monitor_abi() {
		let dir = tempfile::tempdir().unwrap();
		let with_abi = |expression: &str| {
			evm_monitor(
				serde_json::json!({"address": USDC, "contract_spec": transfer_abi()}),
				serde_json::json!({"functions": [], "transactions": [], "events": [
					{"signature": "Transfer(address,address,uint256)", "expression": expression}
				]}),
			)
		};
		write_snapshot(dir.path(), "good", &with_abi("value >= 1000000"));
		assert!(load(dir.path(), "good").await.is_ok());

		write_snapshot(dir.path(), "typo", &with_abi("typo_amount >= 1"));
		let err = load(dir.path(), "typo").await.err().unwrap();
		assert!(err.contains("unknown parameter 'typo_amount'"), "{}", err);

		write_snapshot(dir.path(), "kind", &with_abi("to > 5"));
		let err = load(dir.path(), "kind").await.err().unwrap();
		assert!(err.contains("'to' is address"), "{}", err);
	}

	#[tokio::test]
	async fn checks_an_event_expression_against_every_contract_defining_it() {
		let renamed_abi = serde_json::json!([{
			"type": "event", "name": "Transfer", "anonymous": false, "inputs": [
				{"name": "from", "type": "address", "indexed": true},
				{"name": "to", "type": "address", "indexed": true},
				{"name": "amount", "type": "uint256", "indexed": false}
			]
		}, {"type": "event", "name": "Paused", "anonymous": false, "inputs": []}]);
		let other = "0xdac17f958d2ee523a2206206994597c13d831ec7";
		let two_contracts = |signature: &str, expression: &str| {
			serde_json::json!({
				"name": "m",
				"paused": false,
				"networks": ["ethereum_mainnet"],
				"addresses": [
					{"address": USDC, "contract_spec": transfer_abi()},
					{"address": other, "contract_spec": renamed_abi}
				],
				"match_conditions": {"functions": [], "transactions": [], "events": [
					{"signature": signature, "expression": expression}
				]},
				"trigger_conditions": [],
				"triggers": ["notify"]
			})
			.to_string()
		};
		let dir = tempfile::tempdir().unwrap();
		let transfer = "Transfer(address,address,uint256)";

		// `amount` exists only in the second contract's Transfer, `value` only in the first's
		for (version, expr, missing_in) in [
			("amount", "amount >= 1", USDC),
			("value", "value >= 1", other),
		] {
			write_snapshot(dir.path(), version, &two_contracts(transfer, expr));
			let err = load(dir.path(), version).await.err().unwrap();
			assert!(err.contains("unknown parameter"), "{}", err);
			assert!(err.contains(missing_in), "{}", err);
		}

		// A name both define is fine
		write_snapshot(
			dir.path(),
			"both",
			&two_contracts(
				transfer,
				"to != '0x0000000000000000000000000000000000000001'",
			),
		);
		assert!(load(dir.path(), "both").await.is_ok());

		// A signature known to take no inputs is not the same as an unknown signature
		write_snapshot(
			dir.path(),
			"paused",
			&two_contracts("Paused()", "value >= 1"),
		);
		let err = load(dir.path(), "paused").await.err().unwrap();
		assert!(err.contains("available: none"), "{}", err);
	}

	#[tokio::test]
	async fn validates_events_against_each_monitor_own_abi_for_a_shared_address() {
		let renamed_abi = serde_json::json!([{
			"type": "event", "name": "Transfer", "anonymous": false, "inputs": [
				{"name": "from", "type": "address", "indexed": true},
				{"name": "to", "type": "address", "indexed": true},
				{"name": "amount", "type": "uint256", "indexed": false}
			]
		}]);
		let monitor = |name: &str, abi: serde_json::Value, expression: &str| {
			serde_json::json!({
				"name": name,
				"paused": false,
				"networks": ["ethereum_mainnet"],
				"addresses": [{"address": USDC, "contract_spec": abi}],
				"match_conditions": {"functions": [], "transactions": [], "events": [
					{"signature": "Transfer(address,address,uint256)", "expression": expression}
				]},
				"trigger_conditions": [],
				"triggers": ["notify"]
			})
			.to_string()
		};
		let dir = tempfile::tempdir().unwrap();
		let write_pair = |version: &str, b_expression: &str| {
			write_snapshot(
				dir.path(),
				version,
				&monitor("a", transfer_abi(), "value >= 1"),
			);
			std::fs::write(
				dir.path().join(version).join("monitors/b.json"),
				monitor("b", renamed_abi.clone(), b_expression),
			)
			.unwrap();
		};

		// Each monitor names its own ABI's parameter: valid, even though the other monitor's
		// ABI for the same address names it differently
		write_pair("valid", "amount >= 1");
		let snapshot = load(dir.path(), "valid").await.unwrap();
		assert_eq!(snapshot.monitors.len(), 2);

		// Monitor b uses monitor a's parameter name, which b's own ABI (the one the filter decodes
		// b's logs with) does not have
		write_pair("invalid", "value >= 1");
		let err = load(dir.path(), "invalid").await.err().unwrap();
		assert!(err.contains("monitor 'b'"), "{}", err);
		assert!(!err.contains("monitor 'a'"), "{}", err);
		assert!(
			err.contains("unknown parameter 'value' (available: amount, from, to)"),
			"{}",
			err
		);
		assert!(err.contains("the ABI this monitor declares for"), "{}", err);
	}

	#[tokio::test]
	async fn validates_events_against_the_first_entry_when_a_monitor_repeats_an_address() {
		// The EVM filter decodes a log with the first of the monitor's entries for the emitting
		// address, so a later entry for the same address (here in another letter case) is ignored
		let renamed_abi = serde_json::json!([{
			"type": "event", "name": "Transfer", "anonymous": false, "inputs": [
				{"name": "from", "type": "address", "indexed": true},
				{"name": "to", "type": "address", "indexed": true},
				{"name": "amount", "type": "uint256", "indexed": false}
			]
		}]);
		let repeated = USDC.to_uppercase().replacen("0X", "0x", 1);
		let monitor = |first: serde_json::Value, expression: &str| {
			serde_json::json!({
				"name": "m",
				"paused": false,
				"networks": ["ethereum_mainnet"],
				"addresses": [first, {"address": repeated, "contract_spec": renamed_abi}],
				"match_conditions": {"functions": [], "transactions": [], "events": [
					{"signature": "Transfer(address,address,uint256)", "expression": expression}
				]},
				"trigger_conditions": [],
				"triggers": ["notify"]
			})
			.to_string()
		};
		let with_spec = serde_json::json!({"address": USDC, "contract_spec": transfer_abi()});
		let dir = tempfile::tempdir().unwrap();

		// Valid for the first entry's ABI, the one the filter uses
		write_snapshot(
			dir.path(),
			"first",
			&monitor(with_spec.clone(), "value >= 1"),
		);
		assert!(load(dir.path(), "first").await.is_ok());

		// Valid only for the second entry's ABI, which the filter never reads
		write_snapshot(dir.path(), "second", &monitor(with_spec, "amount >= 1"));
		let err = load(dir.path(), "second").await.err().unwrap();
		assert!(
			err.contains("unknown parameter 'amount' (available: from, to, value)"),
			"{}",
			err
		);

		// The first entry has no spec, so the filter decodes no events for the address and the
		// second entry's ABI is not used to reject the expression
		write_snapshot(
			dir.path(),
			"unspecified",
			&monitor(serde_json::json!({"address": USDC}), "value >= 1"),
		);
		assert!(load(dir.path(), "unspecified").await.is_ok());
	}

	#[tokio::test]
	async fn validates_functions_against_the_abi_the_engine_resolves_for_the_address() {
		// The EVM filter decodes calls with the first spec in the snapshot for the called address,
		// whichever monitor declared it, so monitor b (no spec of its own) is checked against a's
		let function_abi = serde_json::json!([{"type": "function", "name": "transfer",
			"stateMutability": "nonpayable",
			"inputs": [{"name": "recipient", "type": "address"}, {"name": "amount", "type": "uint256"}],
			"outputs": [{"name": "", "type": "bool"}]}]);
		let monitor = |name: &str, address: serde_json::Value, expression: &str| {
			serde_json::json!({
				"name": name,
				"paused": false,
				"networks": ["ethereum_mainnet"],
				"addresses": [address],
				"match_conditions": {"events": [], "transactions": [], "functions": [
					{"signature": "transfer(address,uint256)", "expression": expression}
				]},
				"trigger_conditions": [],
				"triggers": ["notify"]
			})
			.to_string()
		};
		let dir = tempfile::tempdir().unwrap();
		let write_pair = |version: &str, b_expression: &str| {
			write_snapshot(
				dir.path(),
				version,
				&monitor(
					"a",
					serde_json::json!({"address": USDC, "contract_spec": function_abi.clone()}),
					"amount > 1",
				),
			);
			std::fs::write(
				dir.path().join(version).join("monitors/b.json"),
				monitor("b", serde_json::json!({"address": USDC}), b_expression),
			)
			.unwrap();
		};

		write_pair("valid", "amount > 5");
		assert!(load(dir.path(), "valid").await.is_ok());

		write_pair("invalid", "value > 5");
		let err = load(dir.path(), "invalid").await.err().unwrap();
		assert!(err.contains("monitor 'b'"), "{}", err);
		assert!(
			err.contains("the ABI the engine decodes calls to"),
			"{}",
			err
		);
	}

	#[tokio::test]
	async fn a_syntax_error_is_reported_without_an_abi_suffix() {
		let dir = tempfile::tempdir().unwrap();
		let monitor = evm_monitor(
			serde_json::json!({"address": USDC, "contract_spec": transfer_abi()}),
			serde_json::json!({"functions": [], "transactions": [], "events": [
				{"signature": "Transfer(address,address,uint256)", "expression": "value >== 5"}
			]}),
		);
		write_snapshot(dir.path(), "v4", &monitor);
		let err = load(dir.path(), "v4").await.err().unwrap();
		assert!(err.contains("invalid expression"), "{}", err);
		assert!(!err.contains("ABI"), "{}", err);
	}

	#[tokio::test]
	async fn rejects_two_trigger_files_sharing_an_id() {
		let dir = tempfile::tempdir().unwrap();
		write_snapshot(
			dir.path(),
			"v3",
			&monitor_json("m", "ethereum_mainnet", "value >= 1"),
		);
		let script = dir.path().join("v3/triggers/notify.py");
		let other = serde_json::json!({"notify": {"name": "other_name", "trigger_type": "script",
			"config": {"language": "Python", "script_path": script, "timeout_ms": 1000}}});
		std::fs::write(dir.path().join("v3/triggers/other.json"), other.to_string()).unwrap();
		let err = load(dir.path(), "v3").await.err().unwrap();
		assert!(err.contains("Duplicate trigger ID"), "{}", err);
	}

	fn solana_monitor(address: &str) -> String {
		serde_json::json!({
			"name": "m",
			"paused": false,
			"networks": ["solana_mainnet"],
			"addresses": [{"address": address}],
			"match_conditions": {"functions": [], "events": [],
				"transactions": [{"status": "Success", "expression": null}]},
			"trigger_conditions": [],
			"triggers": ["notify"]
		})
		.to_string()
	}

	#[tokio::test]
	async fn rejects_a_solana_address_outside_the_running_watcher_filter() {
		let solana = network("solana_mainnet", BlockChainType::Solana);
		let boot = "BPFLoaderUpgradeab1e11111111111111111111111";
		let other = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
		let filtered = WatchScope::new(&[(
			solana.clone(),
			vec![
				crate::utils::tests::builders::evm::monitor::MonitorBuilder::new()
					.networks(vec!["solana_mainnet".to_string()])
					.address(boot)
					.build(),
			],
		)]);
		assert_eq!(
			filtered.solana_address_filters["solana_mainnet"],
			HashSet::from([boot.to_string()])
		);

		let dir = tempfile::tempdir().unwrap();
		write_snapshot(dir.path(), "same", &solana_monitor(boot));
		write_snapshot(dir.path(), "other", &solana_monitor(other));

		assert!(load_in(
			dir.path(),
			"same",
			std::slice::from_ref(&solana),
			filtered.clone()
		)
		.await
		.is_ok());
		let err = load_in(dir.path(), "other", std::slice::from_ref(&solana), filtered)
			.await
			.err()
			.unwrap();
		assert!(
			err.contains(other) && err.contains("does not fetch"),
			"{}",
			err
		);

		// Base58 keys are case-sensitive: this is a different 32-byte key from `other`, so a
		// watcher filtered on `other` would not fetch it
		let case_variant = "TokenKegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
		let filtered_on_other = WatchScope {
			networks: vec![solana.clone()],
			solana_address_filters: HashMap::from([(
				"solana_mainnet".to_string(),
				HashSet::from([other.to_string()]),
			)]),
		};
		write_snapshot(dir.path(), "case", &solana_monitor(case_variant));
		let err = load_in(
			dir.path(),
			"case",
			std::slice::from_ref(&solana),
			filtered_on_other.clone(),
		)
		.await
		.err()
		.unwrap();
		assert!(err.contains(case_variant), "{}", err);
		assert!(load_in(
			dir.path(),
			"other",
			std::slice::from_ref(&solana),
			filtered_on_other
		)
		.await
		.is_ok());

		// A watcher that boots with no addresses fetches whole blocks, so any address fits
		let unfiltered = WatchScope::new(&[(solana.clone(), vec![])]);
		assert!(unfiltered.solana_address_filters.is_empty());
		assert!(load_in(dir.path(), "other", &[solana], unfiltered)
			.await
			.is_ok());
	}

	fn stellar_monitor(contract_spec: Option<serde_json::Value>) -> String {
		let mut address = serde_json::json!({
			"address": "CA6PUJLBYKZKUEKLZJMKBZLEKP2OTHANDEOWSFF44FTSYLKQPIICCJBE"
		});
		if let Some(spec) = contract_spec {
			address["contract_spec"] = spec;
		}
		serde_json::json!({
			"name": "m",
			"paused": false,
			"networks": ["stellar_mainnet"],
			"addresses": [address],
			"match_conditions": {"events": [], "transactions": [], "functions": [
				{"signature": "swap(Address,U32,U32,U128,U128)", "expression": null}
			]},
			"trigger_conditions": [],
			"triggers": ["notify"]
		})
		.to_string()
	}

	#[tokio::test]
	async fn rejects_stellar_function_conditions_without_a_contract_spec() {
		let stellar = network("stellar_mainnet", BlockChainType::Stellar);
		let scope = WatchScope {
			networks: vec![stellar.clone()],
			..Default::default()
		};
		let spec = serde_json::json!([{"function_v0": {"doc": "", "name": "swap", "inputs": [
			{"doc": "", "name": "user", "type_": "address"},
			{"doc": "", "name": "in_idx", "type_": "u32"},
			{"doc": "", "name": "out_idx", "type_": "u32"},
			{"doc": "", "name": "in_amount", "type_": "u128"},
			{"doc": "", "name": "out_min", "type_": "u128"}
		], "outputs": ["u128"]}}]);

		let dir = tempfile::tempdir().unwrap();
		write_snapshot(dir.path(), "inline", &stellar_monitor(Some(spec)));
		write_snapshot(dir.path(), "missing", &stellar_monitor(None));

		assert!(load_in(
			dir.path(),
			"inline",
			std::slice::from_ref(&stellar),
			scope.clone()
		)
		.await
		.is_ok());
		// No inline spec, and this network has no RPC to fetch one from
		let err = load_in(dir.path(), "missing", &[stellar], scope)
			.await
			.err()
			.unwrap();
		assert!(err.contains("no contract spec"), "{}", err);
	}

	// --- Poller: publication, retry and backoff ---

	fn publish(dir: &Path, version: &str) {
		std::fs::write(dir.join("CURRENT"), version).unwrap();
	}

	async fn poll_with(
		poller: &mut ReloadPoller,
		now: Instant,
		rules: &RuleSet<()>,
		result: Result<(), &str>,
	) -> PollOutcome {
		poller
			.poll(now, rules, |version| async move {
				result.map(|_| snapshot(&version)).map_err(str::to_string)
			})
			.await
	}

	#[tokio::test]
	async fn a_failed_version_is_retried_with_backoff_and_activates_once_it_loads() {
		let dir = tempfile::tempdir().unwrap();
		let interval = Duration::from_secs(5);
		let mut poller = ReloadPoller::new(dir.path(), interval);
		let rules = RuleSet::new(snapshot("v1"));
		let t0 = Instant::now();

		assert_eq!(
			poll_with(&mut poller, t0, &rules, Ok(())).await,
			PollOutcome::Unread
		);

		publish(dir.path(), "v2");
		let first = poll_with(&mut poller, t0, &rules, Err("v2: directory not found")).await;
		assert!(
			matches!(&first, PollOutcome::Failed { attempts: 1, retry_in, report: true, .. } if *retry_in == interval),
			"{:?}",
			first
		);
		assert_eq!(rules.current().version, "v1", "the active rules stay live");

		// Not due yet: the loader is not called
		let early = poller
			.poll(t0 + Duration::from_secs(1), &rules, |_| async {
				panic!("loaded before the retry was due")
			})
			.await;
		assert_eq!(early, PollOutcome::Waiting);

		// Same error again: retried, backoff doubled, not reported again
		let second = poll_with(
			&mut poller,
			t0 + interval,
			&rules,
			Err("v2: directory not found"),
		)
		.await;
		assert!(
			matches!(&second, PollOutcome::Failed { attempts: 2, retry_in, report: false, .. } if *retry_in == interval * 2),
			"{:?}",
			second
		);

		// The directory is readable now
		let third = poll_with(&mut poller, t0 + interval * 3, &rules, Ok(())).await;
		assert_eq!(
			third,
			PollOutcome::Activated {
				version: "v2".to_string(),
				previous: "v1".to_string()
			}
		);
		assert_eq!(rules.current().version, "v2");
	}

	#[tokio::test]
	async fn backoff_is_bounded_and_a_changed_or_stale_error_is_reported_again() {
		let dir = tempfile::tempdir().unwrap();
		let mut poller = ReloadPoller::new(dir.path(), Duration::from_secs(5));
		let rules = RuleSet::new(snapshot("v1"));
		publish(dir.path(), "v2");

		let mut now = Instant::now();
		let mut last = PollOutcome::Idle;
		for _ in 0..10 {
			last = poll_with(&mut poller, now, &rules, Err("rpc timeout")).await;
			if let PollOutcome::Failed { retry_in, .. } = &last {
				assert!(*retry_in <= MAX_RETRY_BACKOFF);
				now += *retry_in;
			}
		}
		assert!(
			matches!(&last, PollOutcome::Failed { retry_in, .. } if *retry_in == MAX_RETRY_BACKOFF),
			"{:?}",
			last
		);

		let changed = poll_with(&mut poller, now, &rules, Err("monitors: bad file")).await;
		assert!(
			matches!(changed, PollOutcome::Failed { report: true, .. }),
			"{:?}",
			changed
		);
		now += MAX_RETRY_BACKOFF;
		let quiet = poll_with(&mut poller, now, &rules, Err("monitors: bad file")).await;
		assert!(
			matches!(quiet, PollOutcome::Failed { report: false, .. }),
			"{:?}",
			quiet
		);
		now += REPORT_EVERY;
		let stale = poll_with(&mut poller, now, &rules, Err("monitors: bad file")).await;
		assert!(
			matches!(stale, PollOutcome::Failed { report: true, .. }),
			"{:?}",
			stale
		);
	}

	#[tokio::test]
	async fn an_unreadable_pointer_keeps_a_pending_retry() {
		let dir = tempfile::tempdir().unwrap();
		let interval = Duration::from_secs(5);
		let mut poller = ReloadPoller::new(dir.path(), interval);
		let rules = RuleSet::new(snapshot("v1"));
		let t0 = Instant::now();

		publish(dir.path(), "v2");
		poll_with(&mut poller, t0, &rules, Err("bad file")).await;

		// CURRENT briefly unreadable (here: missing) says nothing about what is published, so the
		// failure is not settled ...
		std::fs::remove_file(dir.path().join("CURRENT")).unwrap();
		assert_eq!(
			poll_with(&mut poller, t0, &rules, Ok(())).await,
			PollOutcome::Unread
		);

		// ... and once it reads again, the same v2 is still in backoff and its attempts continue
		publish(dir.path(), "v2");
		assert_eq!(
			poll_with(&mut poller, t0, &rules, Ok(())).await,
			PollOutcome::Waiting
		);
		let next = poll_with(&mut poller, t0 + interval, &rules, Err("bad file")).await;
		assert!(
			matches!(&next, PollOutcome::Failed { attempts: 2, .. }),
			"{:?}",
			next
		);
	}

	#[tokio::test]
	async fn an_unreadable_pointer_keeps_the_reported_failure_until_a_confirmed_return() {
		let dir = tempfile::tempdir().unwrap();
		let mut poller = ReloadPoller::new(dir.path(), Duration::from_secs(5));
		let rules = RuleSet::new(snapshot("v1"));
		let health = EngineHealth::new(&[], chrono::Utc::now());
		let t0 = Instant::now();
		let mut step = async |result: Result<(), &str>| {
			let outcome = poll_with(&mut poller, t0, &rules, result).await;
			record_health(&health, &outcome, chrono::Utc::now());
			health.status(&rules, chrono::Utc::now()).rules.failing
		};

		publish(dir.path(), "v2");
		assert!(step(Err("bad file")).await.is_some());

		std::fs::remove_file(dir.path().join("CURRENT")).unwrap();
		let failing = step(Ok(()))
			.await
			.expect("failure kept while CURRENT is unreadable");
		assert_eq!(failing.version, "v2");

		// Pointing CURRENT back at the active version is a confirmed return, which settles it
		publish(dir.path(), "v1");
		assert_eq!(step(Ok(())).await, None);
	}

	#[tokio::test]
	async fn republishing_clears_a_pending_retry() {
		let dir = tempfile::tempdir().unwrap();
		let mut poller = ReloadPoller::new(dir.path(), Duration::from_secs(5));
		let rules = RuleSet::new(snapshot("v1"));
		let t0 = Instant::now();

		publish(dir.path(), "v2");
		poll_with(&mut poller, t0, &rules, Err("not readable yet")).await;

		// Pointing back at the active version drops the pending v2 ...
		publish(dir.path(), "v1");
		assert_eq!(
			poll_with(&mut poller, t0, &rules, Ok(())).await,
			PollOutcome::Idle
		);
		// ... so republishing v2 tries it at once, without waiting out the backoff
		publish(dir.path(), "v2");
		assert!(matches!(
			poll_with(&mut poller, t0, &rules, Ok(())).await,
			PollOutcome::Activated { .. }
		));

		// A different version also skips the previous version's backoff
		publish(dir.path(), "v3");
		poll_with(&mut poller, t0, &rules, Err("bad")).await;
		publish(dir.path(), "v4");
		assert!(matches!(
			poll_with(&mut poller, t0, &rules, Ok(())).await,
			PollOutcome::Activated { .. }
		));
		assert_eq!(rules.current().version, "v4");
	}

	#[tokio::test]
	async fn a_publication_whose_directory_appears_late_activates_with_the_real_loader() {
		let dir = tempfile::tempdir().unwrap();
		let ethereum = network("ethereum_mainnet", BlockChainType::EVM);
		let network_service = NetworkService::new_with_repository(NetworkRepository {
			networks: HashMap::from([(ethereum.slug.clone(), ethereum.clone())]),
		})
		.unwrap();
		let scope = WatchScope {
			networks: vec![ethereum],
			..Default::default()
		};
		let client_pool = Arc::new(ClientPool::new());
		let interval = Duration::from_secs(5);
		let mut poller = ReloadPoller::new(dir.path(), interval);
		let boot = snapshot_with_service("boot");
		let rules = RuleSet::new(boot);
		let load = |version: String| {
			let (dir, network_service, scope, client_pool) =
				(dir.path(), &network_service, &scope, &client_pool);
			async move { load_snapshot(dir, &version, network_service, scope, client_pool).await }
		};
		let t0 = Instant::now();

		publish(dir.path(), "v2");
		let missing = poller.poll(t0, &rules, load).await;
		assert!(
			matches!(missing, PollOutcome::Failed { .. }),
			"{:?}",
			missing
		);
		assert_eq!(rules.current().version, "boot");

		write_snapshot(
			dir.path(),
			"v2",
			&monitor_json("m", "ethereum_mainnet", "value >= 1"),
		);
		let activated = poller.poll(t0 + interval, &rules, load).await;
		assert!(
			matches!(activated, PollOutcome::Activated { .. }),
			"{:?}",
			activated
		);
		assert_eq!(rules.current().version, "v2");
		assert_eq!(rules.current().monitors.len(), 1);
	}

	fn snapshot_with_service(version: &str) -> RuleSnapshot<DefaultTriggerExecutionService> {
		let trigger_service = TriggerService::new_with_repository(TriggerRepository {
			triggers: HashMap::new(),
		})
		.unwrap();
		RuleSnapshot {
			version: version.to_string(),
			monitors: vec![],
			contract_specs: vec![],
			trigger_scripts: HashMap::new(),
			trigger_execution_service: Arc::new(TriggerExecutionService::new(
				trigger_service,
				NotificationService::new(),
			)),
		}
	}
}
