//! A Rust port of upstream `SessionManager` (`scrapling/spiders/session.py`).
//!
//! Upstream keeps named, pre-configured session objects in an insertion-ordered
//! mapping, remembers one *default* session, records which sessions are
//! *lazy*, resolves a request's session ID (`request.sid` or the default),
//! starts all non-lazy sessions once and closes them all again.
//!
//! RustScrapling builds one session object per MCP request and starts it at
//! construction time (a browser session owns a live browser, an HTTP session
//! owns a cookie jar), so the port keeps the observable contract rather than
//! the lifecycle:
//!
//! * registration order is preserved (`session_ids`, iteration, default
//!   reassignment after `pop`),
//! * duplicate IDs, unknown IDs and "no sessions" are distinguishable typed
//!   errors with upstream's wording,
//! * `add(.., default)` and `add(.., lazy)` record the same state; `start`
//!   reports what it deferred instead of starting it, and `drain` returns every
//!   registration so the caller can close each session object.
//!
//! The MCP backend (`RuntimeBackend`) is the only owner of this registry, so
//! there is one session table per process, exactly like upstream's server.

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
        }
    }
}

impl std::error::Error for SessionManagerError {}

/// What `start()` did, matching upstream's "start the ones that are not alive"
/// loop. Rust sessions are already running when registered, so `started` is
/// always empty and `deferred` lists the `lazy` registrations upstream skips.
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

    /// Upstream `start()`: idempotent, skips `lazy` registrations.
    pub fn start(&mut self) -> StartReport {
        if self.started {
            return StartReport::default();
        }
        self.started = true;
        StartReport {
            // Registered sessions already own a running browser/HTTP client.
            started: Vec::new(),
            deferred: self.lazy.clone(),
        }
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

    #[test]
    fn the_not_found_message_lists_the_registered_sessions() {
        let mut manager = SessionManager::new();
        manager.add("alpha", 1, AddOptions::new()).unwrap();
        manager.add("beta", 2, AddOptions::new()).unwrap();
        let message = manager.get("gamma").unwrap_err().to_string();
        assert_eq!(message, "Session 'gamma' not found. Available: alpha, beta");
    }
}
