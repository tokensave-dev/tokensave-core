//! Scoped native-search fallback with automatic tokensave recovery (#1258).
//!
//! Agent integrations steer code searches to tokensave: a `PreToolUse`-style
//! hook denies a native `grep`/`rg` for a symbol the index defines, and the
//! agent is told to use the MCP tools instead. When a tokensave query fails,
//! is unsupported or finds nothing, the agent needs native search for *that*
//! query, without being denied again and without the bypass outliving it.
//! This module is the agent-independent policy for that hand-off. Hooks,
//! the MCP server and plugins call it; none of them keeps its own state.
//!
//! # Model
//!
//! * **Outcomes.** The producer of a tokensave result (the MCP server, or a
//!   hook that probes the index) records a [`SearchOutcome`]: a hit, an empty
//!   result, an unsupported query, a transient provider error or a persistent
//!   one. Each is handled differently.
//! * **One-shot grants.** Any outcome other than a hit leaves a *grant* for
//!   that query. The next native search for the same query consumes it and
//!   is allowed. The grant is gone after one use, or after
//!   [`Policy::grant_ttl`], whether or not the native search succeeds, so the
//!   next independent query goes back to tokensave with no manual step.
//! * **Scope.** State is stored in the project's state directory, so it never
//!   crosses repositories (or linked worktrees, which have their own). A
//!   grant is keyed by its normalized query, so concurrent operations on
//!   different queries never share one. A grant recorded with a session id
//!   matches only that session; one recorded without a session (a producer
//!   that cannot see the agent's session) matches any session of the same
//!   repository, and is still limited to that one query, one use and the TTL.
//! * **Circuit breaker.** Provider errors are counted per repository. After
//!   [`Policy::failure_threshold`] consecutive transient errors, or one
//!   persistent error, the breaker opens: native search is allowed for every
//!   query, and callers stop retrying tokensave, until a cooldown elapses.
//!   The cooldown doubles on each consecutive trip up to
//!   [`Policy::max_cooldown`]. When it elapses the breaker is half-open: the
//!   next query is steered to tokensave again as a probe. Any answer from the
//!   provider (hit, empty or unsupported) closes it; another error reopens it.
//! * **Bounded retries.** [`SearchFallback::retry`] allows a transient error
//!   to be retried up to [`Policy::max_attempts`] attempts, never while the
//!   breaker is open, and never for empty or unsupported results, which a
//!   retry cannot change.
//! * **Diagnostics.** Every decision is logged through [`crate::debug_log`]
//!   under the `search_fallback` subsystem, and [`SearchFallback::snapshot`]
//!   reports the breaker, the active grants and the recent fallback and
//!   recovery events for `doctor`-style output.
//!
//! The state file is guarded by an exclusive lock and replaced atomically,
//! because each hook call is its own short-lived process. A missing or
//! unreadable state file is treated as empty: it can only make a native
//! search be steered to tokensave once more, never block one indefinitely.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};

/// File in the project state directory holding the fallback state.
pub const STATE_FILENAME: &str = "search-fallback.json";

/// Lock file serializing updates to [`STATE_FILENAME`].
pub const LOCK_FILENAME: &str = "search-fallback.lock";

/// Format version of the state file. A file with another version is ignored.
const STATE_VERSION: u32 = 1;

/// Longest normalized query kept as a grant key, in bytes.
pub const MAX_QUERY_LEN: usize = 256;

/// Most recent events kept for diagnostics.
const HISTORY_LEN: usize = 32;

/// `debug_log` subsystem for every event this module emits.
const LOG_SUBSYSTEM: &str = "search_fallback";

/// Result of one tokensave query, as reported by whoever ran it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchOutcome {
    /// The query returned results. tokensave served it.
    Hit,
    /// The query ran and matched nothing.
    Empty,
    /// tokensave cannot answer this kind of query (for example a regex or a
    /// text search over files it does not index).
    Unsupported,
    /// The provider failed in a way a retry may fix: a locked or busy
    /// database, a timeout, a server that is still starting.
    TransientError,
    /// The provider cannot serve the repository until something changes: no
    /// index, an incompatible or corrupt database.
    PersistentError,
}

impl SearchOutcome {
    /// `true` when the provider itself failed, as opposed to answering.
    pub fn is_provider_error(self) -> bool {
        matches!(self, Self::TransientError | Self::PersistentError)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Empty => "empty",
            Self::Unsupported => "unsupported",
            Self::TransientError => "transient_error",
            Self::PersistentError => "persistent_error",
        }
    }
}

/// Why a native search was allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackReason {
    /// tokensave ran this query and found nothing.
    Empty,
    /// tokensave cannot answer this query.
    Unsupported,
    /// tokensave failed on this query with a retryable error.
    TransientError,
    /// tokensave cannot serve this repository.
    PersistentError,
    /// The breaker is open: tokensave failed repeatedly and is cooling down.
    ProviderCoolingDown,
}

impl FallbackReason {
    fn from_outcome(outcome: SearchOutcome) -> Option<Self> {
        match outcome {
            SearchOutcome::Hit => None,
            SearchOutcome::Empty => Some(Self::Empty),
            SearchOutcome::Unsupported => Some(Self::Unsupported),
            SearchOutcome::TransientError => Some(Self::TransientError),
            SearchOutcome::PersistentError => Some(Self::PersistentError),
        }
    }

    /// Stable snake-case name, for messages and logs.
    pub fn name(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Unsupported => "unsupported",
            Self::TransientError => "transient_error",
            Self::PersistentError => "persistent_error",
            Self::ProviderCoolingDown => "provider_cooling_down",
        }
    }
}

/// What a hook should do with a native search it is about to steer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeDecision {
    /// No fallback applies: apply the normal tokensave redirect policy.
    /// `probing` is `true` when the breaker has just left its cooldown and
    /// this query is the probe that decides whether tokensave recovered.
    PreferTokensave { probing: bool },
    /// Let the native search run.
    AllowNative {
        reason: FallbackReason,
        /// For a cooldown, when tokensave will be tried again.
        retry_tokensave_at: Option<SystemTime>,
    },
}

impl NativeDecision {
    /// `true` for [`NativeDecision::AllowNative`].
    pub fn allows_native(self) -> bool {
        matches!(self, Self::AllowNative { .. })
    }
}

/// Whether a failed tokensave query should be attempted again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    /// Try again after `delay`.
    Retry { delay: Duration },
    /// Stop: answer with the failure and let the native fallback take over.
    GiveUp,
}

/// Tunables. [`Policy::default`] is what the integrations use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// How long an unused grant stays valid.
    pub grant_ttl: Duration,
    /// Most attempts (first try included) for one query with transient
    /// errors.
    pub max_attempts: u32,
    /// Delay before the first retry; later retries wait proportionally longer.
    pub retry_delay: Duration,
    /// Consecutive transient errors that open the breaker.
    pub failure_threshold: u32,
    /// Cooldown after the first trip.
    pub base_cooldown: Duration,
    /// Longest cooldown, however many times the breaker trips in a row.
    pub max_cooldown: Duration,
    /// Most grants kept at once; the oldest are dropped first.
    pub max_grants: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            grant_ttl: Duration::from_secs(120),
            max_attempts: 2,
            retry_delay: Duration::from_millis(100),
            failure_threshold: 3,
            base_cooldown: Duration::from_secs(30),
            max_cooldown: Duration::from_secs(600),
            max_grants: 64,
        }
    }
}

impl Policy {
    fn cooldown_for_trip(&self, trips: u32) -> Duration {
        let doublings = trips.saturating_sub(1).min(31);
        self.base_cooldown
            .saturating_mul(1u32 << doublings)
            .min(self.max_cooldown)
    }
}

/// State of the per-repository circuit breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakerState {
    /// tokensave is in use.
    Closed,
    /// tokensave is cooling down; native search is allowed for every query.
    Open,
    /// The cooldown elapsed; the next query probes tokensave.
    HalfOpen,
}

/// What [`SearchFallback::record`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recorded {
    /// A one-shot grant was stored for the query.
    pub granted: bool,
    /// Breaker state after the outcome.
    pub breaker: BreakerState,
    /// The outcome closed a breaker that was open or half-open.
    pub recovered: bool,
}

/// Kind of a diagnostic event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// A grant was stored after a failed or empty tokensave query.
    Granted,
    /// A native search consumed a grant.
    FallbackUsed,
    /// A native search was allowed because the breaker is open.
    CooldownFallback,
    /// The breaker opened.
    Tripped,
    /// The breaker closed after a successful probe.
    Recovered,
}

/// One diagnostic event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub at_unix_ms: u64,
    pub kind: EventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<FallbackReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

/// Breaker status for diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BreakerStatus {
    pub state: BreakerState,
    pub consecutive_failures: u32,
    pub trips: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_until_unix_ms: Option<u64>,
}

/// An unexpired grant, for diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GrantStatus {
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub reason: FallbackReason,
    pub expires_unix_ms: u64,
}

/// Everything [`SearchFallback::snapshot`] reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    pub breaker: BreakerStatus,
    pub grants: Vec<GrantStatus>,
    /// Oldest first.
    pub recent_events: Vec<Event>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Grant {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    query: String,
    reason: FallbackReason,
    created_unix_ms: u64,
    expires_unix_ms: u64,
}

impl Grant {
    fn matches(&self, session: Option<&str>, query: &str) -> bool {
        self.query == query
            && match self.session.as_deref() {
                None => true,
                Some(owner) => session == Some(owner),
            }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Breaker {
    consecutive_failures: u32,
    trips: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open_until_unix_ms: Option<u64>,
}

impl Breaker {
    fn state(&self, now: u64) -> BreakerState {
        match self.open_until_unix_ms {
            None => BreakerState::Closed,
            Some(until) if now < until => BreakerState::Open,
            Some(_) => BreakerState::HalfOpen,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    version: u32,
    #[serde(default)]
    grants: Vec<Grant>,
    #[serde(default)]
    breaker: Breaker,
    #[serde(default)]
    history: VecDeque<Event>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            grants: Vec::new(),
            breaker: Breaker::default(),
            history: VecDeque::new(),
        }
    }
}

impl State {
    fn push_event(&mut self, event: Event) {
        if self.history.len() == HISTORY_LEN {
            self.history.pop_front();
        }
        self.history.push_back(event);
    }

    /// Drop expired grants, and clamp times a clock step backwards left far
    /// in the future so that nothing outlives its configured bound.
    fn prune(&mut self, now: u64, policy: &Policy) {
        let ttl = millis(policy.grant_ttl);
        self.grants.retain(|grant| {
            now < grant.expires_unix_ms && grant.created_unix_ms <= now.saturating_add(ttl)
        });
        if let Some(until) = self.breaker.open_until_unix_ms {
            let cap = now.saturating_add(millis(policy.max_cooldown));
            self.breaker.open_until_unix_ms = Some(until.min(cap));
        }
    }
}

/// Fallback state of one repository.
///
/// `state_dir` is the project's state directory
/// ([`crate::config::get_tokensave_dir`]), which already keeps one repository
/// (and one worktree) apart from another.
#[derive(Debug, Clone)]
pub struct SearchFallback {
    state_dir: PathBuf,
    policy: Policy,
}

impl SearchFallback {
    /// Fallback state stored in `state_dir`, with the default [`Policy`].
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            policy: Policy::default(),
        }
    }

    /// Replace the policy.
    #[must_use]
    pub fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        self
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    /// Path of the state file.
    pub fn state_path(&self) -> PathBuf {
        self.state_dir.join(STATE_FILENAME)
    }

    /// Record the outcome of a tokensave query.
    ///
    /// `session` is the agent session the query belongs to, when the caller
    /// knows it. `query` is the searched term, in the form the hook will see
    /// it in: a symbol name, not a whole command line (see
    /// [`normalize_query`]).
    pub fn record(
        &self,
        session: Option<&str>,
        query: &str,
        outcome: SearchOutcome,
        now: SystemTime,
    ) -> io::Result<Recorded> {
        let now = unix_ms(now);
        let policy = self.policy;
        let key = normalize_query(query);
        let recorded = self.update(now, |state| {
            let before = state.breaker.state(now);
            let mut recovered = false;
            if outcome.is_provider_error() {
                let trip = outcome == SearchOutcome::PersistentError
                    || before == BreakerState::HalfOpen
                    || state.breaker.consecutive_failures + 1 >= policy.failure_threshold;
                state.breaker.consecutive_failures =
                    state.breaker.consecutive_failures.saturating_add(1);
                if trip && before != BreakerState::Open {
                    state.breaker.trips = state.breaker.trips.saturating_add(1);
                    let cooldown = policy.cooldown_for_trip(state.breaker.trips);
                    state.breaker.open_until_unix_ms = Some(now.saturating_add(millis(cooldown)));
                    state.push_event(Event {
                        at_unix_ms: now,
                        kind: EventKind::Tripped,
                        reason: FallbackReason::from_outcome(outcome),
                        query: None,
                    });
                }
            } else {
                // The provider answered: it is healthy, whatever the answer.
                recovered = before != BreakerState::Closed;
                state.breaker = Breaker::default();
                if recovered {
                    state.push_event(Event {
                        at_unix_ms: now,
                        kind: EventKind::Recovered,
                        reason: None,
                        query: key.clone(),
                    });
                }
            }

            let mut granted = false;
            if let Some(key) = &key {
                state
                    .grants
                    .retain(|grant| !(grant.query == *key && grant.session.as_deref() == session));
                if let Some(reason) = FallbackReason::from_outcome(outcome) {
                    if state.grants.len() >= policy.max_grants {
                        let excess = state.grants.len() + 1 - policy.max_grants;
                        state.grants.drain(..excess);
                    }
                    state.grants.push(Grant {
                        session: session.map(str::to_owned),
                        query: key.clone(),
                        reason,
                        created_unix_ms: now,
                        expires_unix_ms: now.saturating_add(millis(policy.grant_ttl)),
                    });
                    state.push_event(Event {
                        at_unix_ms: now,
                        kind: EventKind::Granted,
                        reason: Some(reason),
                        query: Some(key.clone()),
                    });
                    granted = true;
                }
            }
            Recorded {
                granted,
                breaker: state.breaker.state(now),
                recovered,
            }
        })?;
        crate::debug_log::event(
            crate::debug_log::Level::Debug,
            LOG_SUBSYSTEM,
            "record",
            || {
                serde_json::json!({
                    "outcome": outcome.name(),
                    "granted": recorded.granted,
                    "breaker": breaker_name(recorded.breaker),
                    "recovered": recorded.recovered,
                })
            },
        );
        Ok(recorded)
    }

    /// Decide whether a native search for `query` may run, consuming the
    /// matching grant if there is one.
    ///
    /// Call this only for a search the hook would otherwise steer to
    /// tokensave. Errors reading the state are reported, not hidden; a caller
    /// that cannot read it should apply its normal policy.
    pub fn decide_native(
        &self,
        session: Option<&str>,
        query: &str,
        now: SystemTime,
    ) -> io::Result<NativeDecision> {
        let now_ms = unix_ms(now);
        let key = normalize_query(query);
        if !self.state_path().exists() {
            log_decision(None, false);
            return Ok(NativeDecision::PreferTokensave { probing: false });
        }
        let decision = self.update(now_ms, |state| {
            if let Some(key) = &key {
                if let Some(index) = state
                    .grants
                    .iter()
                    .position(|grant| grant.matches(session, key))
                {
                    let grant = state.grants.remove(index);
                    state.push_event(Event {
                        at_unix_ms: now_ms,
                        kind: EventKind::FallbackUsed,
                        reason: Some(grant.reason),
                        query: Some(grant.query),
                    });
                    return NativeDecision::AllowNative {
                        reason: grant.reason,
                        retry_tokensave_at: None,
                    };
                }
            }
            match state.breaker.state(now_ms) {
                BreakerState::Open => {
                    state.push_event(Event {
                        at_unix_ms: now_ms,
                        kind: EventKind::CooldownFallback,
                        reason: Some(FallbackReason::ProviderCoolingDown),
                        query: key.clone(),
                    });
                    NativeDecision::AllowNative {
                        reason: FallbackReason::ProviderCoolingDown,
                        retry_tokensave_at: state.breaker.open_until_unix_ms.map(from_unix_ms),
                    }
                }
                BreakerState::HalfOpen => NativeDecision::PreferTokensave { probing: true },
                BreakerState::Closed => NativeDecision::PreferTokensave { probing: false },
            }
        })?;
        match decision {
            NativeDecision::AllowNative { reason, .. } => log_decision(Some(reason), false),
            NativeDecision::PreferTokensave { probing } => log_decision(None, probing),
        }
        Ok(decision)
    }

    /// Whether a tokensave query that ended in `outcome` after `attempt`
    /// attempts (the first try counts as 1) should be tried again.
    pub fn retry(
        &self,
        outcome: SearchOutcome,
        attempt: u32,
        now: SystemTime,
    ) -> io::Result<RetryDecision> {
        if outcome != SearchOutcome::TransientError || attempt >= self.policy.max_attempts {
            return Ok(RetryDecision::GiveUp);
        }
        if self.breaker_state(now)? == BreakerState::Open {
            return Ok(RetryDecision::GiveUp);
        }
        Ok(RetryDecision::Retry {
            delay: self.policy.retry_delay.saturating_mul(attempt.max(1)),
        })
    }

    /// Current breaker state.
    pub fn breaker_state(&self, now: SystemTime) -> io::Result<BreakerState> {
        let now = unix_ms(now);
        let mut state = self.read()?;
        state.prune(now, &self.policy);
        Ok(state.breaker.state(now))
    }

    /// Breaker, active grants and recent events, for diagnostics.
    pub fn snapshot(&self, now: SystemTime) -> io::Result<Snapshot> {
        let now = unix_ms(now);
        let mut state = self.read()?;
        state.prune(now, &self.policy);
        Ok(Snapshot {
            breaker: BreakerStatus {
                state: state.breaker.state(now),
                consecutive_failures: state.breaker.consecutive_failures,
                trips: state.breaker.trips,
                open_until_unix_ms: state.breaker.open_until_unix_ms,
            },
            grants: state
                .grants
                .into_iter()
                .map(|grant| GrantStatus {
                    query: grant.query,
                    session: grant.session,
                    reason: grant.reason,
                    expires_unix_ms: grant.expires_unix_ms,
                })
                .collect(),
            recent_events: state.history.into_iter().collect(),
        })
    }

    /// Forget every grant and close the breaker.
    pub fn reset(&self) -> io::Result<()> {
        match fs::remove_file(self.state_path()) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    fn read(&self) -> io::Result<State> {
        match fs::read(self.state_path()) {
            Ok(bytes) => Ok(parse_state(&bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(State::default()),
            Err(error) => Err(error),
        }
    }

    /// Read, change and atomically replace the state under the lock.
    fn update<T>(&self, now: u64, change: impl FnOnce(&mut State) -> T) -> io::Result<T> {
        fs::create_dir_all(&self.state_dir)?;
        let lock = lock_file(&self.state_dir.join(LOCK_FILENAME))?;
        lock.lock_exclusive()?;
        let mut state = self.read()?;
        state.prune(now, &self.policy);
        let result = change(&mut state);
        let bytes = serde_json::to_vec(&state).map_err(io::Error::other)?;
        let mut file = tempfile::NamedTempFile::new_in(&self.state_dir)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist(self.state_path())
            .map_err(|error| error.error)?;
        // Dropping the handle releases the lock.
        drop(lock);
        Ok(result)
    }
}

/// Normalize a searched term into a grant key.
///
/// Trims whitespace, surrounding quotes and `\b` word-boundary anchors, and
/// lowercases ASCII, so `"\bFooBar\b"` and `foobar` share a key. Returns
/// `None` for an empty term. Terms longer than [`MAX_QUERY_LEN`] bytes are
/// cut at a character boundary.
pub fn normalize_query(query: &str) -> Option<String> {
    let mut term = query.trim();
    for quote in ['"', '\''] {
        if term.len() >= 2 && term.starts_with(quote) && term.ends_with(quote) {
            term = &term[1..term.len() - 1];
        }
    }
    let term = term
        .trim_start_matches("\\b")
        .trim_end_matches("\\b")
        .trim();
    if term.is_empty() {
        return None;
    }
    let mut end = term.len().min(MAX_QUERY_LEN);
    while !term.is_char_boundary(end) {
        end -= 1;
    }
    Some(term[..end].to_ascii_lowercase())
}

fn parse_state(bytes: &[u8]) -> State {
    match serde_json::from_slice::<State>(bytes) {
        Ok(state) if state.version == STATE_VERSION => state,
        Ok(_) | Err(_) => {
            crate::debug_log::event(
                crate::debug_log::Level::Warn,
                LOG_SUBSYSTEM,
                "state_discarded",
                || serde_json::json!({ "bytes": bytes.len() }),
            );
            State::default()
        }
    }
}

fn lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

fn log_decision(reason: Option<FallbackReason>, probing: bool) {
    crate::debug_log::event(
        crate::debug_log::Level::Debug,
        LOG_SUBSYSTEM,
        "decide_native",
        || {
            serde_json::json!({
                "decision": if reason.is_some() { "allow_native" } else { "prefer_tokensave" },
                "reason": reason.map(FallbackReason::name),
                "probing": probing,
            })
        },
    );
}

fn breaker_name(state: BreakerState) -> &'static str {
    match state {
        BreakerState::Closed => "closed",
        BreakerState::Open => "open",
        BreakerState::HalfOpen => "half_open",
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn unix_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, millis)
}

fn from_unix_ms(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_000_000 + secs)
    }

    fn store(dir: &tempfile::TempDir) -> SearchFallback {
        SearchFallback::new(dir.path())
    }

    #[test]
    fn normalize_strips_anchors_quotes_and_case() {
        assert_eq!(
            normalize_query("  \"\\bFooBar\\b\" "),
            Some("foobar".into())
        );
        assert_eq!(normalize_query("'x'"), Some("x".into()));
        assert_eq!(normalize_query("\\b\\b"), None);
        let long = "é".repeat(MAX_QUERY_LEN);
        let key = normalize_query(&long).unwrap_or_default();
        assert!(key.len() <= MAX_QUERY_LEN && !key.is_empty());
    }

    #[test]
    fn no_state_prefers_tokensave_without_writing() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fallback = store(&dir);
        let decision = fallback.decide_native(Some("s"), "foo", at(0))?;
        assert_eq!(decision, NativeDecision::PreferTokensave { probing: false });
        assert!(!fallback.state_path().exists());
        Ok(())
    }

    #[test]
    fn hit_leaves_no_grant() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fallback = store(&dir);
        let recorded = fallback.record(Some("s"), "foo", SearchOutcome::Hit, at(0))?;
        assert!(!recorded.granted);
        assert!(!fallback
            .decide_native(Some("s"), "foo", at(1))?
            .allows_native());
        Ok(())
    }

    /// failure → native fallback → next query back on tokensave, whether the
    /// native search worked or not (nothing is recorded for it either way).
    #[test]
    fn grant_is_one_shot_and_scoped_to_its_query() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fallback = store(&dir);
        for outcome in [
            SearchOutcome::Empty,
            SearchOutcome::Unsupported,
            SearchOutcome::TransientError,
        ] {
            fallback.reset()?;
            assert!(fallback.record(Some("s"), "Foo", outcome, at(0))?.granted);
            assert!(
                !fallback
                    .decide_native(Some("s"), "bar", at(1))?
                    .allows_native(),
                "{outcome:?}: another query must not use the grant"
            );
            assert_eq!(
                fallback.decide_native(Some("s"), "\\bfoo\\b", at(1))?,
                NativeDecision::AllowNative {
                    reason: FallbackReason::from_outcome(outcome).unwrap_or(FallbackReason::Empty),
                    retry_tokensave_at: None,
                }
            );
            assert!(
                !fallback
                    .decide_native(Some("s"), "foo", at(2))?
                    .allows_native(),
                "{outcome:?}: the grant must be spent after one use"
            );
        }
        Ok(())
    }

    #[test]
    fn grant_expires() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fallback = store(&dir);
        fallback.record(None, "foo", SearchOutcome::Empty, at(0))?;
        let ttl = fallback.policy().grant_ttl.as_secs();
        assert!(!fallback
            .decide_native(None, "foo", at(ttl))?
            .allows_native());
        Ok(())
    }

    #[test]
    fn grant_does_not_leak_across_sessions_or_repositories() -> io::Result<()> {
        let repo_a = tempfile::tempdir()?;
        let repo_b = tempfile::tempdir()?;
        let a = store(&repo_a);
        let b = store(&repo_b);
        a.record(Some("s1"), "foo", SearchOutcome::Empty, at(0))?;
        assert!(!a.decide_native(Some("s2"), "foo", at(1))?.allows_native());
        assert!(!a.decide_native(None, "foo", at(1))?.allows_native());
        assert!(!b.decide_native(Some("s1"), "foo", at(1))?.allows_native());
        assert!(a.decide_native(Some("s1"), "foo", at(1))?.allows_native());

        // A producer that cannot see the session grants to the repository.
        a.record(None, "foo", SearchOutcome::Empty, at(2))?;
        assert!(a.decide_native(Some("s2"), "foo", at(3))?.allows_native());
        assert!(!a.decide_native(Some("s1"), "foo", at(3))?.allows_native());
        Ok(())
    }

    #[test]
    fn hit_clears_a_pending_grant() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fallback = store(&dir);
        fallback.record(Some("s"), "foo", SearchOutcome::TransientError, at(0))?;
        fallback.record(Some("s"), "foo", SearchOutcome::Hit, at(1))?;
        assert!(!fallback
            .decide_native(Some("s"), "foo", at(2))?
            .allows_native());
        Ok(())
    }

    #[test]
    fn retries_are_bounded_and_only_for_transient_errors() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fallback = store(&dir);
        let max = fallback.policy().max_attempts;
        assert!(matches!(
            fallback.retry(SearchOutcome::TransientError, 1, at(0))?,
            RetryDecision::Retry { .. }
        ));
        assert_eq!(
            fallback.retry(SearchOutcome::TransientError, max, at(0))?,
            RetryDecision::GiveUp
        );
        for outcome in [
            SearchOutcome::Hit,
            SearchOutcome::Empty,
            SearchOutcome::Unsupported,
            SearchOutcome::PersistentError,
        ] {
            assert_eq!(fallback.retry(outcome, 1, at(0))?, RetryDecision::GiveUp);
        }
        Ok(())
    }

    /// Persistent failures open the breaker (no retries, native allowed for
    /// every query), then tokensave is probed again and recovers on its own.
    #[test]
    fn breaker_trips_cools_down_and_recovers() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fallback = store(&dir);
        let policy = *fallback.policy();
        let threshold = u64::from(policy.failure_threshold);
        for second in 0..threshold - 1 {
            let recorded =
                fallback.record(None, "foo", SearchOutcome::TransientError, at(second))?;
            assert_eq!(recorded.breaker, BreakerState::Closed);
        }
        let recorded =
            fallback.record(None, "foo", SearchOutcome::TransientError, at(threshold))?;
        assert_eq!(recorded.breaker, BreakerState::Open);

        // Open: no retries, and unrelated queries may use native search
        // repeatedly without a grant.
        assert_eq!(
            fallback.retry(SearchOutcome::TransientError, 1, at(threshold))?,
            RetryDecision::GiveUp
        );
        let opened = at(threshold);
        for _ in 0..3 {
            let decision = fallback.decide_native(Some("s"), "bar", at(threshold + 1))?;
            assert_eq!(
                decision,
                NativeDecision::AllowNative {
                    reason: FallbackReason::ProviderCoolingDown,
                    retry_tokensave_at: Some(opened + policy.base_cooldown),
                }
            );
        }

        // Cooldown over: probe TokenSave; a failed probe doubles the cooldown.
        let probe_at = threshold + policy.base_cooldown.as_secs();
        assert_eq!(
            fallback.decide_native(Some("s"), "bar", at(probe_at))?,
            NativeDecision::PreferTokensave { probing: true }
        );
        let recorded = fallback.record(
            Some("s"),
            "bar",
            SearchOutcome::TransientError,
            at(probe_at),
        )?;
        assert_eq!(recorded.breaker, BreakerState::Open);
        let snapshot = fallback.snapshot(at(probe_at))?;
        assert_eq!(snapshot.breaker.trips, 2);
        assert_eq!(
            snapshot.breaker.open_until_unix_ms,
            Some(unix_ms(at(probe_at) + policy.base_cooldown * 2))
        );

        // A successful probe closes it, and is visible in diagnostics.
        let next_probe = probe_at + 2 * policy.base_cooldown.as_secs();
        let recorded = fallback.record(Some("s"), "baz", SearchOutcome::Empty, at(next_probe))?;
        assert!(recorded.recovered);
        assert_eq!(recorded.breaker, BreakerState::Closed);
        assert!(!fallback
            .decide_native(Some("s"), "qux", at(next_probe))?
            .allows_native());
        let snapshot = fallback.snapshot(at(next_probe))?;
        assert_eq!(snapshot.breaker.state, BreakerState::Closed);
        assert!(snapshot
            .recent_events
            .iter()
            .any(|event| event.kind == EventKind::Recovered));
        assert!(snapshot
            .recent_events
            .iter()
            .any(|event| event.kind == EventKind::CooldownFallback));
        Ok(())
    }

    #[test]
    fn persistent_error_trips_at_once_and_cooldown_is_capped() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let policy = Policy::default();
        let fallback = store(&dir);
        let recorded = fallback.record(None, "foo", SearchOutcome::PersistentError, at(0))?;
        assert_eq!(recorded.breaker, BreakerState::Open);
        assert_eq!(policy.cooldown_for_trip(1), policy.base_cooldown);
        assert_eq!(policy.cooldown_for_trip(40), policy.max_cooldown);
        Ok(())
    }

    #[test]
    fn errors_while_open_do_not_extend_the_cooldown() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fallback = store(&dir);
        fallback.record(None, "a", SearchOutcome::PersistentError, at(0))?;
        let first = fallback.snapshot(at(0))?.breaker;
        fallback.record(None, "b", SearchOutcome::PersistentError, at(5))?;
        let second = fallback.snapshot(at(5))?.breaker;
        assert_eq!(first.open_until_unix_ms, second.open_until_unix_ms);
        assert_eq!(second.trips, 1);
        Ok(())
    }

    #[test]
    fn corrupt_state_is_discarded() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fallback = store(&dir);
        fs::write(fallback.state_path(), b"{not json")?;
        assert!(!fallback.decide_native(None, "foo", at(0))?.allows_native());
        fallback.record(None, "foo", SearchOutcome::Empty, at(0))?;
        assert!(fallback.decide_native(None, "foo", at(1))?.allows_native());
        Ok(())
    }

    #[test]
    fn grants_are_bounded() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let policy = Policy {
            max_grants: 2,
            ..Policy::default()
        };
        let fallback = store(&dir).with_policy(policy);
        for query in ["a", "b", "c"] {
            fallback.record(None, query, SearchOutcome::Empty, at(0))?;
        }
        let queries: Vec<_> = fallback
            .snapshot(at(0))?
            .grants
            .into_iter()
            .map(|grant| grant.query)
            .collect();
        assert_eq!(queries, ["b", "c"]);
        Ok(())
    }

    #[test]
    fn concurrent_records_keep_every_grant() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let fallback = store(&dir);
        std::thread::scope(|scope| {
            for worker in 0..8 {
                let fallback = fallback.clone();
                scope.spawn(move || {
                    let _ = fallback.record(
                        Some("s"),
                        &format!("q{worker}"),
                        SearchOutcome::Empty,
                        at(0),
                    );
                });
            }
        });
        assert_eq!(fallback.snapshot(at(0))?.grants.len(), 8);
        Ok(())
    }
}
