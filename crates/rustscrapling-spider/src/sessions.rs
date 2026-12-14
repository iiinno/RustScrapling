//! Upstream `SessionManager` (`scrapling/spiders/session.py`) and the fetcher
//! that routes spider requests to the session named by `Request.sid`.
//!
//! Upstream keeps *objects* in the registry; `configure_sessions` builds them.
//! RustScrapling separates the two steps because a session may own a live HTTP
//! or browser engine that only the platform (CLI, MCP, tests) can construct:
//! the parser registers a [`SessionSpec`], and [`SessionSet::build`] turns the
//! registry into one [`Fetcher`] per entry with a caller-supplied factory.
//!
//! Observable behaviour follows upstream:
//!
//! * insertion order is kept (`session_ids`, iteration),
//! * the first registration becomes the default unless `default` is set,
//! * `pop` of the default reassigns it to the next registration,
//! * duplicates and unknown IDs are typed errors with upstream's wording,
//! * `request.sid` selects the session, an empty `sid` means the default.

use crate::{Fetcher, RequestFetchFuture, SpiderFetchError, SpiderParser, SpiderRequest};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// The session id `Spider.configure_sessions` registers by default
/// (upstream `manager.add("default", FetcherSession())`).
pub const DEFAULT_SESSION: &str = "default";

/// Upstream session classes a `configure_sessions` override can ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    /// Upstream `FetcherSession`: the static HTTP client.
    Static,
    /// Upstream `AsyncStealthySession`: a browser session.
    Browser,
}

/// What `configure_sessions` registers instead of a live session object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionSpec {
    pub kind: SessionKind,
}

impl SessionSpec {
    /// Upstream default session (`FetcherSession()`).
    pub fn static_session() -> Self {
        Self {
            kind: SessionKind::Static,
        }
    }

    /// Upstream `AsyncStealthySession()`.
    pub fn browser() -> Self {
        Self {
            kind: SessionKind::Browser,
        }
    }
}

/// Upstream `add(..., default=False, lazy=False)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AddOptions {
    /// Make this session the default for requests without a `sid`.
    pub default: bool,
    /// Upstream `lazy=True`: start it on first use instead of eagerly.
    pub lazy: bool,
}

impl AddOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn as_default(mut self) -> Self {
        self.default = true;
        self
    }

    pub fn lazy(mut self) -> Self {
        self.lazy = true;
        self
    }
}

/// Upstream `SessionManager` failures, with upstream's messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionError {
    /// Upstream `ValueError(f"Session '{id}' already registered")`.
    AlreadyRegistered(String),
    /// Upstream `KeyError(f"Session '{id}' not found. Available: ...")`.
    NotFound { id: String, available: Vec<String> },
    /// Upstream `RuntimeError("No sessions registered")`.
    NoSessions,
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyRegistered(id) => write!(formatter, "Session '{id}' already registered"),
            Self::NotFound { id, available } => write!(
                formatter,
                "Session '{id}' not found. Available: {}",
                available.join(", ")
            ),
            Self::NoSessions => write!(formatter, "No sessions registered"),
        }
    }
}

impl std::error::Error for SessionError {}

/// Insertion-ordered registry of named sessions with one default, the Rust
/// counterpart of upstream `SessionManager`.
#[derive(Clone, Debug)]
pub struct SessionManager<S> {
    entries: Vec<(String, S)>,
    default_session_id: Option<String>,
    lazy: Vec<String>,
}

impl<S> Default for SessionManager<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S> SessionManager<S> {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            default_session_id: None,
            lazy: Vec::new(),
        }
    }

    /// Upstream `add`: register a session, reject duplicates and remember the
    /// default. The first registration wins the default unless `default` is
    /// requested, exactly like upstream.
    pub fn add(
        &mut self,
        id: impl Into<String>,
        session: S,
        options: AddOptions,
    ) -> Result<&mut Self, SessionError> {
        let id = id.into();
        if self.entries.iter().any(|(name, _)| *name == id) {
            return Err(SessionError::AlreadyRegistered(id));
        }
        if options.default || self.default_session_id.is_none() {
            self.default_session_id = Some(id.clone());
        }
        if options.lazy {
            self.lazy.push(id.clone());
        }
        self.entries.push((id, session));
        Ok(self)
    }

    /// Upstream `pop`: remove a session and, when it was the default, hand the
    /// default over to the next remaining registration.
    pub fn pop(&mut self, id: &str) -> Result<S, SessionError> {
        let Some(index) = self.entries.iter().position(|(name, _)| name == id) else {
            return Err(SessionError::NotFound {
                id: id.to_owned(),
                available: self.session_ids(),
            });
        };
        let (name, session) = self.entries.remove(index);
        self.lazy.retain(|lazy| *lazy != name);
        if self.default_session_id.as_deref() == Some(name.as_str()) {
            self.default_session_id = self.entries.first().map(|(name, _)| name.clone());
        }
        Ok(session)
    }

    /// Upstream `remove`.
    pub fn remove(&mut self, id: &str) -> Result<(), SessionError> {
        self.pop(id).map(|_| ())
    }

    /// Upstream `default_session_id` property.
    pub fn default_session_id(&self) -> Result<&str, SessionError> {
        self.default_session_id
            .as_deref()
            .ok_or(SessionError::NoSessions)
    }

    /// Upstream `session_ids` property.
    pub fn session_ids(&self) -> Vec<String> {
        self.entries.iter().map(|(name, _)| name.clone()).collect()
    }

    /// Upstream `get`.
    pub fn get(&self, id: &str) -> Result<&S, SessionError> {
        self.entries
            .iter()
            .find(|(name, _)| name == id)
            .map(|(_, session)| session)
            .ok_or_else(|| SessionError::NotFound {
                id: id.to_owned(),
                available: self.session_ids(),
            })
    }

    /// Upstream `__contains__`.
    pub fn contains(&self, id: &str) -> bool {
        self.entries.iter().any(|(name, _)| name == id)
    }

    /// Upstream `__len__`.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether the session was registered with `lazy=True`.
    pub fn is_lazy(&self, id: &str) -> bool {
        self.lazy.iter().any(|lazy| lazy == id)
    }

    /// Registrations in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &S)> {
        self.entries
            .iter()
            .map(|(name, session)| (name.as_str(), session))
    }

    /// Upstream `fetch` routing: `request.sid or default_session_id`.
    pub fn session_for<'a>(&'a self, request: &SpiderRequest) -> Result<&'a S, SessionError> {
        if request.sid.is_empty() {
            let id = self.default_session_id()?;
            self.get(id)
        } else {
            self.get(&request.sid)
        }
    }
}

/// Why a spider's session configuration is unusable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionConfigError {
    /// Upstream `SessionConfigurationError(f"Error in {cls}.configure_sessions(): {e}")`.
    Configure { spider: String, message: String },
    /// Upstream `SessionConfigurationError(f"{cls}.configure_sessions() did not add any sessions")`.
    NoSessions { spider: String },
}

impl std::fmt::Display for SessionConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Configure { spider, message } => {
                write!(
                    formatter,
                    "Error in {spider}.configure_sessions(): {message}"
                )
            }
            Self::NoSessions { spider } => {
                write!(
                    formatter,
                    "{spider}.configure_sessions() did not add any sessions"
                )
            }
        }
    }
}

impl std::error::Error for SessionConfigError {}

/// Upstream `Spider.__init__`'s session step: configure, wrap failures, and
/// reject a spider that registered nothing.
pub fn configured_sessions(
    parser: &dyn SpiderParser,
) -> Result<SessionManager<SessionSpec>, SessionConfigError> {
    let spider = parser.spider_name().to_owned();
    let mut manager = SessionManager::new();
    parser
        .configure_sessions(&mut manager)
        .map_err(|message| SessionConfigError::Configure {
            spider: spider.clone(),
            message,
        })?;
    if manager.is_empty() {
        return Err(SessionConfigError::NoSessions { spider });
    }
    Ok(manager)
}

/// What `SessionSet::start` did, the Rust counterpart of the loop in upstream
/// `SessionManager.start()`: the sessions it started and the `lazy` ones it
/// left for their first request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionStartReport {
    /// Registrations whose fetcher was built by this call.
    pub started: Vec<String>,
    /// `lazy` registrations the call skipped.
    pub deferred: Vec<String>,
}

type SessionFactory = dyn Fn(&str, SessionSpec) -> Result<Arc<dyn Fetcher>, String> + Send + Sync;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Routes every request to the fetcher registered under the session id, like
/// upstream `SessionManager.fetch`.
///
/// `request.sid` wins; an empty `sid` uses the default session. An unknown
/// `sid` fails with [`SpiderFetchError::UnknownSession`] instead of silently
/// falling back, because upstream raises too.
///
/// Upstream keeps session *objects* and starts them with `__aenter__`; this set
/// keeps either already built fetchers ([`SessionSet::new`]) or a factory plus
/// the registered [`SessionSpec`]s ([`SessionSet::build`]). Building a fetcher
/// is the Rust form of starting one, so the timing matches upstream:
///
/// * [`SessionSet::start`] builds every non-`lazy` registration once
///   (upstream `SessionManager.start`),
/// * a `lazy` registration is built when its first request arrives (upstream
///   `SessionManager.fetch`'s `if sid in self._lazy_sessions and not
///   session._is_alive`),
/// * both are idempotent and thread-safe: a fetcher is built at most once.
pub struct SessionSet {
    default_session_id: String,
    default_index: usize,
    /// Registration order, with the spec a factory builds from.
    registrations: Vec<(String, SessionSpec)>,
    /// O(1) lookup from session id to index in `registrations`/`slots`/`counts`.
    index_by_id: HashMap<String, usize>,
    lazy: Vec<String>,
    /// Lock-free per-session warm fetcher slots aligned with `registrations`.
    slots: Vec<OnceLock<Arc<dyn Fetcher>>>,
    /// Serializes cold lazy/eager factory initialization per `SessionSet`.
    init_lock: Mutex<()>,
    factory: Option<Arc<SessionFactory>>,
    started: Mutex<bool>,
    /// Lock-free per-session request counters aligned with `registrations`.
    counts: Vec<AtomicUsize>,
}

impl SessionSet {
    /// Build from already constructed fetchers, keeping insertion order. The
    /// fetchers are ready to use, so `start` has nothing left to start.
    pub fn new(
        sessions: Vec<(String, Arc<dyn Fetcher>)>,
        default_session_id: impl Into<String>,
    ) -> Result<Self, SessionError> {
        let default_session_id = default_session_id.into();
        let Some(default_index) = sessions
            .iter()
            .position(|(id, _)| *id == default_session_id)
        else {
            return Err(SessionError::NotFound {
                id: default_session_id,
                available: sessions.into_iter().map(|(id, _)| id).collect(),
            });
        };
        let mut registrations = Vec::with_capacity(sessions.len());
        let mut index_by_id = HashMap::with_capacity(sessions.len());
        let mut slots = Vec::with_capacity(sessions.len());
        let mut counts = Vec::with_capacity(sessions.len());
        for (idx, (id, fetcher)) in sessions.into_iter().enumerate() {
            index_by_id.insert(id.clone(), idx);
            let slot = OnceLock::new();
            let _ = slot.set(fetcher);
            slots.push(slot);
            // No factory, so the spec is never used; the kind is only a label.
            registrations.push((id, SessionSpec::static_session()));
            counts.push(AtomicUsize::new(0));
        }
        Ok(Self {
            default_session_id,
            default_index,
            registrations,
            index_by_id,
            lazy: Vec::new(),
            slots,
            init_lock: Mutex::new(()),
            factory: None,
            started: Mutex::new(false),
            counts,
        })
    }

    /// Register one fetcher per [`SessionSpec`] with a platform factory. The
    /// factory receives the registered id and the session type, so a caller can
    /// construct a static or browser engine (or a deterministic mock in tests).
    ///
    /// Nothing is constructed here: upstream's `SessionManager.start` (or the
    /// first request for a `lazy` session) decides when a session starts.
    pub fn build<F>(manager: &SessionManager<SessionSpec>, factory: F) -> Result<Self, String>
    where
        F: Fn(&str, SessionSpec) -> Result<Arc<dyn Fetcher>, String> + Send + Sync + 'static,
    {
        let default_session_id = manager
            .default_session_id()
            .map_err(|error| error.to_string())?
            .to_owned();
        let mut registrations = Vec::with_capacity(manager.len());
        let mut index_by_id = HashMap::with_capacity(manager.len());
        let mut slots = Vec::with_capacity(manager.len());
        let mut counts = Vec::with_capacity(manager.len());
        let mut lazy = Vec::new();
        let mut default_index = 0usize;
        for (idx, (id, spec)) in manager.iter().enumerate() {
            if id == default_session_id {
                default_index = idx;
            }
            if manager.is_lazy(id) {
                lazy.push(id.to_owned());
            }
            index_by_id.insert(id.to_owned(), idx);
            registrations.push((id.to_owned(), *spec));
            slots.push(OnceLock::new());
            counts.push(AtomicUsize::new(0));
        }
        let factory: Arc<SessionFactory> = Arc::new(factory);
        Ok(Self {
            default_session_id,
            default_index,
            registrations,
            index_by_id,
            lazy,
            slots,
            init_lock: Mutex::new(()),
            factory: Some(factory),
            started: Mutex::new(false),
            counts,
        })
    }

    pub fn default_session_id(&self) -> &str {
        &self.default_session_id
    }

    pub fn session_ids(&self) -> Vec<String> {
        self.registrations
            .iter()
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Whether the registration asked for `lazy=True` (upstream
    /// `_lazy_sessions`).
    pub fn is_lazy(&self, id: &str) -> bool {
        self.lazy.iter().any(|lazy| lazy == id)
    }

    /// Session ids whose fetcher has been built (started), sorted by id.
    pub fn started_sessions(&self) -> Vec<String> {
        let mut started: Vec<String> = self
            .registrations
            .iter()
            .zip(&self.slots)
            .filter_map(|((id, _), slot)| slot.get().map(|_| id.clone()))
            .collect();
        started.sort();
        started
    }

    /// Whether [`SessionSet::start`] ran to completion.
    pub fn is_started(&self) -> bool {
        *lock(&self.started)
    }

    /// Upstream `SessionManager.start`: start every session that is not `lazy`
    /// and not running yet, once. A second call does nothing.
    ///
    /// A factory failure is reported as [`SpiderFetchError::Backend`] because
    /// upstream propagates the exception out of `start()` the same way.
    pub fn start(&self) -> Result<SessionStartReport, SpiderFetchError> {
        let mut started = lock(&self.started);
        if *started {
            return Ok(SessionStartReport::default());
        }
        let mut report = SessionStartReport {
            started: Vec::new(),
            deferred: self.lazy.clone(),
        };
        for (idx, (id, _)) in self.registrations.iter().enumerate() {
            if self.is_lazy(id) || self.slots[idx].get().is_some() {
                continue;
            }
            self.build_one_idx(idx)?;
            report.started.push(id.clone());
        }
        *started = true;
        Ok(report)
    }

    /// Requests dispatched per session id. The crawl engine reports the same
    /// numbers through `CrawlSummary::sessions_requests_count`, which is the
    /// authoritative counter for a run.
    pub fn request_counts(&self) -> BTreeMap<String, usize> {
        let mut map = BTreeMap::new();
        for ((id, _), counter) in self.registrations.iter().zip(&self.counts) {
            let count = counter.load(Ordering::Relaxed);
            if count > 0 {
                map.insert(id.clone(), count);
            }
        }
        map
    }

    fn build_one_idx(&self, idx: usize) -> Result<Arc<dyn Fetcher>, SpiderFetchError> {
        let (id, spec) = &self.registrations[idx];
        let Some(factory) = &self.factory else {
            return Err(SpiderFetchError::UnknownSession(id.clone()));
        };
        let _guard = lock(&self.init_lock);
        // Another thread may have started the same session meanwhile.
        if let Some(fetcher) = self.slots[idx].get() {
            return Ok(Arc::clone(fetcher));
        }
        let fetcher = factory(id, *spec).map_err(SpiderFetchError::Backend)?;
        let _ = self.slots[idx].set(Arc::clone(&fetcher));
        Ok(fetcher)
    }

    #[inline]
    fn resolve_index(&self, sid: &str) -> Result<usize, SpiderFetchError> {
        if sid.is_empty() {
            return Ok(self.default_index);
        }
        if self.registrations.len() <= 4 {
            for (idx, (name, _)) in self.registrations.iter().enumerate() {
                if name == sid {
                    return Ok(idx);
                }
            }
            return Err(SpiderFetchError::UnknownSession(sid.to_owned()));
        }
        self.index_by_id
            .get(sid)
            .copied()
            .ok_or_else(|| SpiderFetchError::UnknownSession(sid.to_owned()))
    }

    #[inline]
    fn session_for_idx(&self, sid: &str) -> Result<(usize, Arc<dyn Fetcher>), SpiderFetchError> {
        let idx = self.resolve_index(sid)?;
        // Lock-free warm fast path via `OnceLock::get`.
        if let Some(fetcher) = self.slots[idx].get() {
            return Ok((idx, Arc::clone(fetcher)));
        }
        let fetcher = self.build_one_idx(idx)?;
        Ok((idx, fetcher))
    }
}

impl Fetcher for SessionSet {
    fn fetch<'a>(&'a self, url: &'a str) -> crate::FetchFuture<'a> {
        Box::pin(async move {
            let (idx, fetcher) = self
                .session_for_idx("")
                .map_err(|error| error.to_string())?;
            let page = fetcher.fetch(url).await?;
            self.counts[idx].fetch_add(1, Ordering::Relaxed);
            Ok(page)
        })
    }

    fn fetch_request<'a>(&'a self, request: &'a SpiderRequest) -> RequestFetchFuture<'a> {
        Box::pin(async move {
            let (idx, fetcher) = self.session_for_idx(&request.sid)?;
            let page = fetcher.fetch_request(request).await?;
            self.counts[idx].fetch_add(1, Ordering::Relaxed);
            Ok(page)
        })
    }
}
