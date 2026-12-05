//! Persistent per-host tier, IP-family, and alternate-endpoint learning
//! methods on [`Fetcher`], split out of `lib.rs` (#187).

use crate::escalate::*;
use crate::*;

impl Fetcher {
    /// Attach a SQLite database for persistent tier learning (§4.3).
    /// Fails when the database cannot be opened or read.
    pub fn with_learning_db(mut self, path: impl Into<PathBuf>) -> Result<Self, String> {
        let path: PathBuf = path.into();
        let store = LearningStore::open(&path)?;
        let export = store.load_all()?;
        {
            let mut map = self.learned.try_lock().map_err(|_| {
                "tier learning is in use; attach the database before fetching".to_string()
            })?;
            let now = Instant::now();
            let mut warmup_domains = export.warmup_domains;
            for (dom, tiers) in export.domains {
                let warmup = warmup_domains.remove(&dom);
                map.insert(
                    dom,
                    Learned {
                        tiers,
                        warmup,
                        expires: now + self.options.learning_ttl,
                    },
                );
            }
            for (dom, warmup) in warmup_domains {
                map.insert(
                    dom,
                    Learned {
                        tiers: BTreeMap::new(),
                        warmup: Some(warmup),
                        expires: now + self.options.learning_ttl,
                    },
                );
            }
        }
        {
            let mut families = self.learned_ip_families.try_lock().map_err(|_| {
                "ip family learning is in use; attach the database before fetching".to_string()
            })?;
            for (dom, family) in export.ip_families {
                families.insert(dom, family);
            }
        }
        {
            let mut alt_map = self.learned_alternates.try_lock().map_err(|_| {
                "alternate learning is in use; attach the database before fetching".to_string()
            })?;
            for (dom, alts) in export.alternates {
                alt_map.insert(dom, alts);
            }
        }
        self.learning_db = Some(Arc::new(std::sync::Mutex::new(store)));
        Ok(self)
    }
    /// Persist one domain's statistics. Learning is advisory: a write error
    /// must not fail the fetch it describes, so it is dropped here.
    pub(crate) fn persist(&self, domain: &str, tier: FetchTier, stats: &TierStats) {
        if let Some(store) = &self.learning_db {
            if let Ok(store) = store.lock() {
                let _ = store.upsert(domain, tier, stats);
            }
        }
    }
    /// Persist one domain's homepage warmup statistics. Advisory only.
    pub(crate) fn persist_warmup(&self, domain: &str, stats: &WarmupStats) {
        if let Some(store) = &self.learning_db {
            if let Ok(store) = store.lock() {
                let _ = store.upsert_warmup(domain, stats);
            }
        }
    }
    pub async fn learned_tier(&self, url: &str) -> Option<FetchTier> {
        let domain = domain(url).ok()?;
        let mut map = self.learned.lock().await;
        match map.get(&domain) {
            Some(entry) if entry.expires > Instant::now() => entry.best_tier(),
            Some(_) => {
                map.remove(&domain);
                None
            }
            None => None,
        }
    }
    /// Return the learned preferred IP address family (`ipv4` / `ipv6`) for `url`'s host (Issue #135).
    pub async fn learned_ip_family(&self, url: &str) -> Option<IpFamily> {
        let dom = domain(url).ok()?;
        self.learned_ip_families.lock().await.get(&dom).copied()
    }
    /// Record and persist the working IP address family (`ipv4` / `ipv6`) for `url`'s host (Issue #135).
    pub async fn record_ip_family(&self, url: &str, family: IpFamily) {
        if let Ok(dom) = domain(url) {
            self.learned_ip_families
                .lock()
                .await
                .insert(dom.clone(), family);
            if let Some(store) = &self.learning_db {
                if let Ok(store) = store.lock() {
                    let _ = store.upsert_ip_family(&dom, family, learning::now_unix_ms());
                }
            }
        }
    }
    pub async fn record_outcome(&self, url: &str, tier: FetchTier, success: bool, elapsed_ms: u64) {
        if let Ok(domain) = domain(url) {
            let now = Instant::now();
            let now_ms = learning::now_unix_ms();
            let updated_stats = {
                let mut map = self.learned.lock().await;
                let entry = map.entry(domain.clone()).or_insert_with(|| Learned {
                    tiers: BTreeMap::new(),
                    warmup: None,
                    expires: now + self.options.learning_ttl,
                });
                if entry.expires <= now {
                    entry.tiers.clear();
                    entry.warmup = None;
                }
                entry.expires = now + self.options.learning_ttl;
                let stats = entry.tiers.entry(tier).or_default();
                stats.record(success, elapsed_ms, now_ms);
                stats.clone()
            };
            self.persist(&domain, tier, &updated_stats);
        }
    }
    /// Record whether a browser-to-HTTP session handoff succeeded for this domain (§5.4).
    pub async fn record_handoff_outcome(&self, url: &str, success: bool) {
        if let Ok(domain) = domain(url) {
            let now = Instant::now();
            let now_ms = learning::now_unix_ms();
            let updated_stats = {
                let mut map = self.learned.lock().await;
                let entry = map.entry(domain.clone()).or_insert_with(|| Learned {
                    tiers: BTreeMap::new(),
                    warmup: None,
                    expires: now + self.options.learning_ttl,
                });
                entry.expires = now + self.options.learning_ttl;
                let stats = entry.tiers.entry(FetchTier::Http).or_default();
                stats.record_handoff(success, now_ms);
                stats.clone()
            };
            self.persist(&domain, FetchTier::Http, &updated_stats);
        }
    }
    #[cfg(test)]
    pub(crate) async fn remember(&self, url: &str, tier: FetchTier) {
        self.record_outcome(url, tier, true, 0).await;
    }
    pub async fn learned_alternate(&self, url: &str) -> Option<String> {
        let dom = domain(url).ok()?;
        let map = self.learned_alternates.lock().await;
        map.get(&dom).and_then(learning::best_alternate_id)
    }
    pub async fn record_alternate_outcome(
        &self,
        url: &str,
        alternate_id: &str,
        success: bool,
        elapsed_ms: u64,
    ) {
        if let Ok(dom) = domain(url) {
            let now_ms = learning::now_unix_ms();
            let updated = {
                let mut map = self.learned_alternates.lock().await;
                let entry = map.entry(dom.clone()).or_default();
                let stats = entry.entry(alternate_id.to_owned()).or_default();
                stats.record(success, elapsed_ms, now_ms);
                stats.clone()
            };
            if let Some(store) = &self.learning_db {
                if let Ok(store) = store.lock() {
                    let _ = store.upsert_alternate(&dom, alternate_id, &updated);
                }
            }
        }
    }
    pub async fn export_learning(&self) -> LearnedExport {
        let now = Instant::now();
        let map = self.learned.lock().await;
        let domains = map
            .iter()
            .filter(|(_, v)| v.expires > now && !v.tiers.is_empty())
            .map(|(k, v)| (k.clone(), v.tiers.clone()))
            .collect();
        let warmup_domains = map
            .iter()
            .filter(|(_, v)| v.expires > now)
            .filter_map(|(k, v)| v.warmup.clone().map(|w| (k.clone(), w)))
            .collect();
        drop(map);
        let ip_families = self
            .learned_ip_families
            .lock()
            .await
            .iter()
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        let alternates = self
            .learned_alternates
            .lock()
            .await
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        LearnedExport {
            schema_version: 1,
            domains,
            warmup_domains,
            ip_families,
            alternates,
        }
    }
    pub async fn export_learning_json(&self) -> Result<String, String> {
        let data = self.export_learning().await;
        serde_json::to_string_pretty(&data).map_err(|e| format!("exporting learning data: {e}"))
    }
    pub async fn import_learning(&self, export: &LearnedExport) {
        let now = Instant::now();
        {
            let mut map = self.learned.lock().await;
            for (domain, tiers) in &export.domains {
                let warmup = export.warmup_domains.get(domain).cloned();
                map.insert(
                    domain.clone(),
                    Learned {
                        tiers: tiers.clone(),
                        warmup,
                        expires: now + self.options.learning_ttl,
                    },
                );
            }
            for (domain, warmup) in &export.warmup_domains {
                map.entry(domain.clone())
                    .and_modify(|entry| {
                        entry.warmup = Some(warmup.clone());
                        entry.expires = now + self.options.learning_ttl;
                    })
                    .or_insert_with(|| Learned {
                        tiers: BTreeMap::new(),
                        warmup: Some(warmup.clone()),
                        expires: now + self.options.learning_ttl,
                    });
            }
        }
        {
            let mut families = self.learned_ip_families.lock().await;
            for (domain, &family) in &export.ip_families {
                families.insert(domain.clone(), family);
            }
        }
        {
            let mut alt_map = self.learned_alternates.lock().await;
            for (domain, alts) in &export.alternates {
                alt_map.insert(domain.clone(), alts.clone());
            }
        }
        if let Some(store) = &self.learning_db {
            if let Ok(store) = store.lock() {
                let _ = store.import_all(export);
            }
        }
    }
    /// Execute an HTTP fetch using a browser `SessionHandoff` and record handoff
    /// success/failure in per-domain tier learning (§5.4 + §4.3).
    pub async fn fetch_with_handoff(
        &self,
        mut request: HttpRequest,
        handoff: &SessionHandoff,
    ) -> Result<FetchResponse, FetchError> {
        let _ = handoff.apply_to_http_request(&mut request);
        let url = request.url.clone();
        match self.fetch(request, FetchTier::Http).await {
            Ok(resp) if resp.success() => {
                self.record_handoff_outcome(&url, true).await;
                Ok(resp)
            }
            Ok(resp) => {
                self.record_handoff_outcome(&url, false).await;
                Ok(resp)
            }
            Err(err) => {
                self.record_handoff_outcome(&url, false).await;
                Err(err)
            }
        }
    }
    pub async fn import_learning_json(&self, json: &str) -> Result<usize, String> {
        let parsed: LearnedExport =
            serde_json::from_str(json).map_err(|e| format!("parsing learning export: {e}"))?;
        let count = parsed.domains.len();
        self.import_learning(&parsed).await;
        Ok(count)
    }
}
