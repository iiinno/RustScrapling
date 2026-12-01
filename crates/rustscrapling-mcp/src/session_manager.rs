//! A Rust port of upstream `SessionManager` (`scrapling/spiders/session.py`).
//!
//! Upstream keeps named, pre-configured session objects in an insertion-ordered
//! mapping, remembers one *default* session, records which sessions are
//! *lazy*, resolves a request's session ID (`request.sid` or the default),
//! starts all non-lazy sessions once (`start`), starts a lazy one on its first
//! request (`fetch`), and closes them all again.
//!
//! Which sessions are running is a property of the session object, not of this
//! registry, so the registry asks through [`SessionLifecycle`]:
//!
//! * `start()` calls [`SessionLifecycle::start`] for every registration that is
//!   neither `lazy` nor already alive, exactly like upstream's
//!   `await session.__aenter__()` loop, and reports what it started and what it
//!   left for first use,
//! * [`SessionManager::start_lazy`] is the first-use half of upstream `fetch`:
//!   it starts one lazy registration that is still not alive,
//! * a failed start is a typed error ([`SessionManagerError::StartFailed`])
//!   instead of a half-started crawl.
//!
//! The MCP backend (`RuntimeBackend`) is the only owner of this registry, so
//! there is one session table per process, exactly like upstream's server. It
//! creates a session's engine (browser launch / HTTP client) in
//! `browser_open`/`open_request_session` *before* registering it, so its
//! [`SessionLifecycle`] reports "already alive" and `start()` has nothing left
//! to do there; the deferral that upstream expresses with `lazy` is expressed
//! by the spider-side `SessionSet`, which constructs a session on `start` or on
//! its first request.

use std::fmt;

/// Upstream `add(..., default=False, lazy=False)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AddOptions {
    /// Upstream `default=True`: make this session the default one.
    pub default: bool,
    /// Upstream `lazy=True`: `start()` leaves it alone.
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

/// The typed failures of [`SessionManager`], worded like upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionManagerError {
    /// Upstream `ValueError(f"Session '{id}' already registered")`.
    AlreadyRegistered(String),
    /// Upstream `KeyError(f"Session '{id}' not found. Available: ...")`.
    NotFound { id: String, available: Vec<String> },
    /// Upstream `RuntimeError("No sessions registered")`.
    NoSessions,
    /// A session could not be started (upstream propagates the exception out of
    /// `session.__aenter__()`).
    StartFailed { id: String, message: String },
}

impl fmt::Display for SessionManagerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRegistered(id) => write!(formatter, "Session '{id}' already registered"),
            Self::NotFound { id, available } => write!(
                formatter,
                "Session '{id}' not found. Available: {}",
                available.join(", ")
            ),
            Self::NoSessions => write!(formatter, "No sessions registered"),
            Self::StartFailed { id, message } => {
                write!(formatter, "Failed to start session '{id}': {message}")
            }
        }
    }
}

impl std::error::Error for SessionManagerError {}

/// The half of a session object `SessionManager.start` needs: upstream reads
/// `session._is_alive` and starts a session with `await session.__aenter__()`.
///
/// Implemented for the MCP backend's session handle. A session whose engine is
/// created before registration is alive as soon as it exists, which is why
/// `start` has nothing to launch there.
pub trait SessionLifecycle {
    /// Upstream `session._is_alive`.
    fn is_alive(&self) -> bool;

    /// Upstream `await session.__aenter__()`: make the session usable.
    fn start(&mut self) -> Result<(), String>;
}

/// What `start()` did, matching upstream's "start the ones that are not alive"
/// loop: `started` names the registrations this call started, `deferred` the
/// `lazy` ones upstream skips and starts on their first request instead.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartReport {
    pub started: Vec<String>,
    pub deferred: Vec<String>,
}

/// Insertion-ordered, default-tracking registry of named sessions.
#[derive(Debug)]
pub struct SessionManager<S> {
    sessions: Vec<(String, S)>,
    default_session_id: Option<String>,
    lazy: Vec<String>,
    started: bool,
}

impl<S> Default for SessionManager<S> {
    fn default() -> Self {
        Self::new()
    }
}

impl<S> SessionManager<S> {
    pub fn new() -> Self {
        Self {
            sessions: Vec::new(),
            default_session_id: None,
            lazy: Vec::new(),
            started: false,
        }
    }

    /// Upstream `add()`: register, reject duplicates, and set the default when
    /// asked to or when nothing is registered yet. Returns `self` so calls can
    /// be chained, like upstream's `return self`.
    pub fn add(
        &mut self,
        id: impl Into<String>,
        session: S,
        options: AddOptions,
    ) -> Result<&mut Self, SessionManagerError> {
        let id = id.into();
        if self.contains(&id) {
            return Err(SessionManagerError::AlreadyRegistered(id));
        }
        if options.default || self.default_session_id.is_none() {
            self.default_session_id = Some(id.clone());
        }
        if options.lazy {
            self.lazy.push(id.clone());
        }
        self.sessions.push((id, session));
        Ok(self)
    }

    /// Upstream `remove()`: drop a registration, discarding the session object.
    pub fn remove(&mut self, id: &str) -> Result<(), SessionManagerError> {
        self.pop(id).map(|_| ())
    }

    /// Upstream `pop()`: remove and return the session; the default moves to
    /// the next remaining registration.
    pub fn pop(&mut self, id: &str) -> Result<S, SessionManagerError> {
        let Some(index) = self.position(id) else {
            return Err(self.not_found(id));
        };
        let (id, session) = self.sessions.remove(index);
        self.lazy.retain(|lazy| *lazy != id);
        if self.default_session_id.as_deref() == Some(id.as_str()) {
            self.default_session_id = self.sessions.first().map(|(id, _)| id.clone());
        }
        Ok(session)
    }

    /// Upstream `get()`: the session for an ID, or a typed error that lists the
    /// registered IDs.
    pub fn get(&self, id: &str) -> Result<&S, SessionManagerError> {
        match self.position(id) {
            Some(index) => Ok(&self.sessions[index].1),
            None => Err(self.not_found(id)),
        }
    }

    pub fn get_mut(&mut self, id: &str) -> Result<&mut S, SessionManagerError> {
        match self.position(id) {
            Some(index) => Ok(&mut self.sessions[index].1),
            None => Err(self.not_found(id)),
        }
    }

    /// Upstream `default_session_id` property: `RuntimeError` when empty.
    pub fn default_session_id(&self) -> Result<&str, SessionManagerError> {
        self.default_session_id
            .as_deref()
            .ok_or(SessionManagerError::NoSessions)
    }

    /// Upstream `session_ids`: registration order.
    pub fn session_ids(&self) -> Vec<&str> {
        self.sessions
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>()
    }

    /// Every registration in order, for `list_sessions`.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &S)> {
        self.sessions
            .iter()
            .map(|(id, session)| (id.as_str(), session))
    }

    /// Upstream `fetch()`'s first line: `request.sid` if set, else the default.
    pub fn resolve(&self, id: Option<&str>) -> Result<(String, &S), SessionManagerError> {
        let id = match id {
            Some(id) => id,
            None => self.default_session_id()?,
        };
        let session = self.get(id)?;
        Ok((id.to_owned(), session))
    }

    pub fn is_lazy(&self, id: &str) -> bool {
        self.lazy.iter().any(|lazy| lazy == id)
    }

    /// Upstream `__contains__`.
    pub fn contains(&self, id: &str) -> bool {
        self.position(id).is_some()
    }

    /// Upstream `__len__`.
    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Upstream `start()`: idempotent, skips `lazy` registrations, and starts
    /// every other registration that is not alive yet.
    ///
    /// A registration that is already alive (the MCP backend's sessions, whose
    /// engine exists before they are registered) is left alone, exactly like
    /// upstream's `if sid not in self._lazy_sessions and not session._is_alive`.
    pub fn start(&mut self) -> Result<StartReport, SessionManagerError>
    where
        S: SessionLifecycle,
    {
        if self.started {
            return Ok(StartReport::default());
        }
        let mut report = StartReport {
            started: Vec::new(),
            deferred: self.lazy.clone(),
        };
        for index in 0..self.sessions.len() {
            let id = self.sessions[index].0.clone();
            if self.is_lazy(&id) || self.sessions[index].1.is_alive() {
                continue;
            }
            self.sessions[index]
                .1
                .start()
                .map_err(|message| SessionManagerError::StartFailed {
                    id: id.clone(),
                    message,
                })?;
            report.started.push(id);
        }
        self.started = true;
        Ok(report)
    }

    /// The first-use half of upstream `fetch()`: start a `lazy` registration
    /// that is not alive, once. Returns whether this call started it.
    ///
    /// Upstream does the same under `self._lazy_lock`; the registry is owned by
    /// one backend under a single lock, so the check and the start cannot
    /// interleave.
    pub fn start_lazy(&mut self, id: &str) -> Result<bool, SessionManagerError>
    where
        S: SessionLifecycle,
    {
        let index = self.position(id).ok_or_else(|| self.not_found(id))?;
        if self.sessions[index].1.is_alive() {
            return Ok(false);
        }
        self.sessions[index]
            .1
            .start()
            .map_err(|message| SessionManagerError::StartFailed {
                id: id.to_owned(),
                message,
            })?;
        Ok(true)
    }

    pub fn is_started(&self) -> bool {
        self.started
    }

    /// Upstream `close()`: hand every registration to the caller, which closes
    /// the session objects, and reset the registry (including `started`).
    pub fn drain(&mut self) -> Vec<(String, S)> {
        self.default_session_id = None;
        self.lazy.clear();
        self.started = false;
        std::mem::take(&mut self.sessions)
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.sessions.iter().position(|(name, _)| name == id)
    }

    fn not_found(&self, id: &str) -> SessionManagerError {
        SessionManagerError::NotFound {
            id: id.to_owned(),
            available: self
                .sessions
                .iter()
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_registration_becomes_the_default_and_pop_reassigns_it() {
        let mut manager = SessionManager::new();
        assert!(manager.default_session_id().is_err());
        manager.add("one", 1, AddOptions::new()).unwrap();
        manager.add("two", 2, AddOptions::new()).unwrap();
        assert_eq!(manager.default_session_id(), Ok("one"));
        manager.pop("one").unwrap();
        assert_eq!(manager.default_session_id(), Ok("two"));
        manager
            .add("three", 3, AddOptions::new().as_default())
            .unwrap();
        assert_eq!(manager.default_session_id(), Ok("three"));
    }

    /// A session double that records whether it was started, like a session
    /// object whose `_is_alive` flips in `__aenter__`.
    #[derive(Default)]
    struct Probe {
        alive: bool,
        starts: usize,
        fails: bool,
    }

    impl SessionLifecycle for Probe {
        fn is_alive(&self) -> bool {
            self.alive
        }

        fn start(&mut self) -> Result<(), String> {
            self.starts += 1;
            if self.fails {
                return Err("browser launch refused".into());
            }
            self.alive = true;
            Ok(())
        }
    }

    /// Upstream `start()`: an idempotent first call that starts exactly the
    /// non-lazy registrations which are not alive yet.
    #[test]
    fn start_starts_the_live_registrations_once_and_defers_lazy_ones() {
        let mut manager = SessionManager::new();
        manager
            .add("eager", Probe::default(), AddOptions::new())
            .unwrap();
        manager
            .add("lazy", Probe::default(), AddOptions::new().lazy())
            .unwrap();
        manager
            .add(
                "running",
                Probe {
                    alive: true,
                    ..Probe::default()
                },
                AddOptions::new(),
            )
            .unwrap();

        let report = manager.start().unwrap();
        assert_eq!(report.started, ["eager"]);
        assert_eq!(report.deferred, ["lazy"]);
        assert!(manager.is_started());
        let eager = manager.get("eager").unwrap();
        assert_eq!((eager.alive, eager.starts), (true, 1));
        // The lazy registration was not touched.
        assert_eq!(manager.get("lazy").unwrap().starts, 0);
        // An already alive registration is not started again.
        assert_eq!(manager.get("running").unwrap().starts, 0);

        // Upstream returns early when `_started` is already true.
        let again = manager.start().unwrap();
        assert_eq!(again, StartReport::default());
        assert_eq!(manager.get("eager").unwrap().starts, 1);

        // The first-use half of `fetch`: only the lazy one starts, once.
        assert_eq!(manager.start_lazy("lazy"), Ok(true));
        assert_eq!(manager.get("lazy").unwrap().starts, 1);
        assert_eq!(manager.start_lazy("lazy"), Ok(false));
        assert_eq!(
            manager.start_lazy("also-eager"),
            Err(SessionManagerError::NotFound {
                id: "also-eager".into(),
                available: vec!["eager".into(), "lazy".into(), "running".into()],
            })
        );
    }

    /// A failing start is a typed error carrying the session id, and the
    /// manager is not marked started, so the caller can retry.
    #[test]
    fn a_failed_start_is_a_typed_error() {
        let mut manager = SessionManager::new();
        manager
            .add(
                "broken",
                Probe {
                    fails: true,
                    ..Probe::default()
                },
                AddOptions::new(),
            )
            .unwrap();
        let error = manager.start().unwrap_err();
        assert_eq!(
            error,
            SessionManagerError::StartFailed {
                id: "broken".into(),
                message: "browser launch refused".into(),
            }
        );
        assert_eq!(
            error.to_string(),
            "Failed to start session 'broken': browser launch refused"
        );
        assert!(!manager.is_started());
        assert_eq!(manager.get("broken").unwrap().starts, 1);
    }

    #[test]
    fn the_not_found_message_lists_the_registered_sessions() {
        let mut manager = SessionManager::new();
        manager.add("alpha", 1, AddOptions::new()).unwrap();
        manager.add("beta", 2, AddOptions::new()).unwrap();
        let message = manager.get("gamma").unwrap_err().to_string();
        assert_eq!(message, "Session 'gamma' not found. Available: alpha, beta");
    }
}
