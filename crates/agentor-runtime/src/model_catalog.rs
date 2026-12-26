//! Immutable model snapshots. Only discovery workers access HTTP; a running session
//! and its delegated workers retain the snapshot they were started with.
use crate::provider_setup;
use agentor_config::{Config, ModelConfig, ProviderConfig};
use agentor_model::{ModelList, ModelMetadata, ReferenceCatalog};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap,
    fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

type Index = ReferenceCatalog;
const HOUR: Duration = Duration::from_secs(3600);

fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let file = fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > 64 * 1024 * 1024 {
        return None;
    }
    serde_json::from_reader(std::io::BufReader::new(file)).ok()
}
fn fresh(path: &Path, ttl: Duration) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < ttl)
}
fn save(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    let dir = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec(value)?)?;
    file.persist(path)?;
    Ok(())
}

fn cache_path(home: &Path, p: &ProviderConfig) -> Option<PathBuf> {
    let key = if let agentor_config::ApiKeySource::Stored { id, .. } = &p.api_key {
        Some(std::borrow::Cow::Owned(format!("account\0{id}")))
    } else {
        provider_setup::key(&p.api_key).ok()?
    };
    let mut hash = blake3::Hasher::new();
    hash.update(p.base_url.as_str().as_bytes())
        .update(&[0])
        .update(key.as_deref().unwrap_or_default().as_bytes());
    let (dialect, scope) = provider_setup::catalog_scope(p);
    if let Some(scope) = scope {
        hash.update(&[0])
            .update(dialect.as_bytes())
            .update(&[0])
            .update(scope.as_bytes());
    }
    Some(
        home.join(".cache/agentor/models")
            .join(format!("{}.json", hash.finalize().to_hex())),
    )
}

pub(super) fn copy_cache(home: &Path, old: &ProviderConfig, new: &ProviderConfig) {
    if let Some(models) = cache_path(home, old).as_deref().and_then(read::<ModelList>) {
        seed(home, new, &models);
    }
}

pub(super) fn seed(home: &Path, p: &ProviderConfig, models: &ModelList) {
    if let Some(path) = cache_path(home, p) {
        let _ = save(&path, models);
    }
}

#[derive(Clone, Default)]
struct Entry {
    data: ModelMetadata,
    window_source: &'static str,
    output_source: &'static str,
}
impl Entry {
    fn inherit(&mut self, data: &ModelMetadata, source: &'static str) {
        if self.data.window.is_none() && data.window.is_some() {
            self.window_source = source;
        }
        if self.data.output.is_none() && data.output.is_some() {
            self.output_source = source;
        }
        self.data.fill(data);
    }
}

#[derive(Default)]
pub(super) struct Snapshot {
    entries: BTreeMap<(String, String), Entry>,
    pub failed: Vec<String>,
    pub stale: bool,
}

/// The reference row of a model: under the provider named like the connection, else
/// under the provider the index places at the connection's address, else under the
/// only provider that knows the ID. An ID several providers share is not guessed.
fn reference<'a>(
    index: &'a Index,
    name: &str,
    provider: &ProviderConfig,
    id: &str,
) -> Option<&'a ModelMetadata> {
    let served_at = index
        .provider_at(provider.base_url.as_str())
        .or((provider.kind == agentor_config::ProviderKind::OpenAi).then_some("openai"));
    for provider in [Some(name), served_at].into_iter().flatten() {
        if let Some(row) = index.providers.get(provider).and_then(|m| m.get(id)) {
            return Some(row);
        }
    }
    let mut matches = index.providers.values().filter_map(|models| models.get(id));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

impl Snapshot {
    fn entry(&self, m: &ModelConfig) -> Option<&Entry> {
        self.entries.get(&(m.provider_name.clone(), m.id.clone()))
    }

    pub fn check_compatible(
        &self,
        config: &Config,
        model: &ModelConfig,
    ) -> Result<(), &'static str> {
        let provider = config
            .providers()
            .get(&model.provider_name)
            .ok_or("Unknown model connection")?;
        if let Some(e) = self.entry(model)
            && !compatible(&e.data, provider.protocol)
        {
            return Err(
                "The selected model does not support the configured protocol, streaming or tools",
            );
        }
        Ok(())
    }

    pub fn resolve(&self, base: &Config) -> Config {
        let ids = self
            .entries
            .iter()
            .filter(|((provider, _), e)| compatible(&e.data, base.providers()[provider].protocol))
            .map(|((provider, id), entry)| {
                (
                    provider.clone(),
                    entry.data.alias.clone().unwrap_or_else(|| id.clone()),
                    id.clone(),
                )
            });
        base.with_catalog(ids, |m| {
            if let Some(e) = self.entry(m) {
                m.context_window = m.context_window.or(e.data.window);
                m.vision = m.vision.or(e.data.vision);
                m.max_output_tokens = m.max_output_tokens.or(e.data.output);
                if m.reasoning_efforts.is_none() {
                    m.reasoning_efforts = e.data.reasoning_efforts.clone();
                }
            }
        })
    }

    pub fn info(&self, base: &Config, key: &str, m: &ModelConfig) -> String {
        let configured = base.model(key).map(|x| x.0);
        let fallback = Entry::default();
        let e = self.entry(m).unwrap_or(&fallback);
        let display = |value: Option<NonZeroU32>, explicit: bool, source: &str| {
            value.map_or_else(
                || "unknown".into(),
                |v| format!("{v} ({})", if explicit { "config" } else { source }),
            )
        };
        let flag = |v| match v {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        };
        let window = display(
            m.context_window,
            configured.is_some_and(|c| c.context_window.is_some()),
            e.window_source,
        );
        let output = display(
            m.max_output_tokens,
            configured.is_some_and(|c| c.max_output_tokens.is_some()),
            e.output_source,
        );
        let d = &e.data;
        let extended = d
            .max_window
            .filter(|n| Some(*n) > m.context_window)
            .map_or_else(String::new, |n| format!("\nExtended window: {n}"));
        format!(
            "{key} → {}\nContext window: {window}{extended}\nMax output: {output}\nTools: {} · Streaming: {} · Vision: {} · Reasoning: {} {}",
            m.id,
            flag(d.tools),
            flag(d.stream),
            flag(m.vision.or(d.vision)),
            flag(d.reasoning),
            reasoning_efforts(base, m)
                .iter()
                .map(|e| e.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Cached,
    Initial,
    Update,
    Force,
}

pub(super) fn reasoning_efforts(
    config: &Config,
    model: &ModelConfig,
) -> Vec<agentor_protocol::ReasoningEffort> {
    let Some(provider) = config.providers().get(&model.provider_name) else {
        return Vec::new();
    };
    // Unknown model capability does not justify populating the picker with guesses.
    // Z.ai is the exception: its API documents the levels for every GLM-5.x model,
    // so the picker offers exactly those even when the connection lists none.
    let zai = is_zai(provider);
    let implicit = zai && model.reasoning_efforts.is_none() && model.reasoning_effort.is_none();
    agentor_protocol::ReasoningEffort::ALL
        .into_iter()
        .filter(|&effort| {
            (implicit
                || model
                    .reasoning_efforts
                    .as_ref()
                    .map_or(model.reasoning_effort == Some(effort), |levels| {
                        levels.contains(&effort)
                    }))
                && provider_setup::accepts_reasoning_effort(provider, model, effort)
        })
        .collect()
}

/// A Chat Completions connection to the official Z.ai hosts.
pub(super) fn is_zai(provider: &agentor_config::ProviderConfig) -> bool {
    provider.protocol != agentor_config::Protocol::Responses
        && provider.kind == agentor_config::ProviderKind::OpenAiCompatible
        && agentor_model::OpenAiCompatible::is_zai(provider.base_url.as_str())
}

pub(super) fn check_reasoning_effort(
    config: &Config,
    model: &ModelConfig,
    effort: agentor_protocol::ReasoningEffort,
) -> Result<(), crate::SetupError> {
    if reasoning_efforts(config, model).contains(&effort) {
        Ok(())
    } else {
        Err(crate::SetupError::ModelEffort {
            model: format!("{}/{}", model.provider_name, model.alias),
            effort,
        })
    }
}

fn compatible(data: &ModelMetadata, protocol: agentor_config::Protocol) -> bool {
    let supported = match protocol {
        agentor_config::Protocol::Responses => data.responses,
        agentor_config::Protocol::ChatCompletions | agentor_config::Protocol::OllamaNative => {
            data.chat
        }
    };
    supported != Some(false) && data.stream != Some(false) && data.tools != Some(false)
}

pub(super) async fn for_setup(config: &Config, home: &Path, refresh: bool) -> Snapshot {
    load(
        config,
        Some(home),
        if refresh { Mode::Force } else { Mode::Cached },
    )
    .await
}

async fn load(config: &Config, home: Option<&Path>, mode: Mode) -> Snapshot {
    let mut snapshot = Snapshot::default();
    let tasks =
        config
            .providers()
            .iter()
            .filter(|(_, p)| p.discovery)
            .map(|(name, p)| async move {
                let path = home.and_then(|h| cache_path(h, p));
                let cached = path.as_deref().and_then(read::<ModelList>);
                let expired = !path.as_deref().is_some_and(|path| fresh(path, HOUR));
                let fetch = mode != Mode::Cached
                    && (cached.is_none()
                        || mode == Mode::Force
                        || (mode == Mode::Update && expired));
                let live = if fetch {
                    match provider_setup::connection(p, None) {
                        Ok(client) => client.list_models().await,
                        Err(_) => None,
                    }
                } else {
                    None
                };
                (name, path, cached, live, fetch, expired)
            });
    let uses_reference = |name: &str| {
        config
            .providers()
            .get(name)
            .is_some_and(provider_setup::uses_reference_catalog)
    };
    for (name, path, cached, live, fetch, expired) in futures_util::future::join_all(tasks).await {
        snapshot.stale |= expired && !fetch;
        if fetch && live.is_none() {
            snapshot.failed.push(name.clone());
        }
        let mut merged = ModelList::new();
        for (id, row) in live.as_ref().or(cached.as_ref()).into_iter().flatten() {
            let mut entry = Entry::default();
            entry.inherit(row, if live.is_some() { "provider" } else { "cache" });
            // Local servers answer detail probes on a best effort, so the cache fills
            // what one refresh missed. A remote catalog is complete: there, a field the
            // provider no longer reports must not outlive it in the cache.
            if !uses_reference(name)
                && let Some(old) = cached.as_ref().and_then(|c| c.get(id))
            {
                entry.inherit(old, "cache");
            }
            merged.insert(id.clone(), entry.data.clone());
            if let Some(path) = &path
                && entry.data.window.is_none()
            {
                let learned = limit_path(path, id);
                if fresh(&learned, HOUR * 24)
                    && let Some(window) = read(&learned)
                {
                    entry.inherit(
                        &ModelMetadata {
                            window: Some(window),
                            ..Default::default()
                        },
                        "observed",
                    );
                }
            }
            snapshot.entries.insert((name.clone(), id.clone()), entry);
        }
        if live.is_some()
            && let Some(path) = path.as_ref()
            && save(path, &merged).is_err()
        {
            agentor_diagnostics::warn!(event = "model_cache_write_failed");
        }
    }
    if let Some(home) = home
        && snapshot.entries.iter().any(|((name, _), e)| {
            uses_reference(name) && (e.data.window.is_none() || e.data.output.is_none())
        })
    {
        let path = home.join(".cache/agentor/models/reference.json");
        let mut index = read::<Index>(&path);
        if mode != Mode::Cached && (index.is_none() || !fresh(&path, HOUR * 24)) {
            if mode == Mode::Initial && index.is_some() {
                snapshot.stale = true;
            } else if let Some(data) = agentor_model::load_reference().await {
                let _ = save(&path, &data);
                index = Some(data);
            }
        }
        if let Some(index) = index {
            for ((name, id), entry) in &mut snapshot.entries {
                if uses_reference(name)
                    && let Some(provider) = config.providers().get(name)
                    && let Some(row) = reference(&index, name, provider, id)
                {
                    entry.inherit(row, "models.dev");
                }
            }
        }
    }
    snapshot
}

// Startup is synchronous, including when invoked within a current-thread Tokio runtime.
fn worker(config: Arc<Config>, home: Option<PathBuf>, mode: Mode) -> CatalogJob {
    std::thread::spawn(move || load_on_worker(&config, home.as_deref(), mode))
}

type CatalogJob = std::thread::JoinHandle<std::io::Result<Snapshot>>;

fn load_on_worker(config: &Config, home: Option<&Path>, mode: Mode) -> std::io::Result<Snapshot> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(rt.block_on(load(config, home, mode)))
}

fn limit_path(path: &Path, id: &str) -> PathBuf {
    path.with_extension(format!("{}.limit", blake3::hash(id.as_bytes()).to_hex()))
}

pub(super) struct Catalog {
    pub base: Arc<Config>,
    pub snapshot: Snapshot,
    home: Option<PathBuf>,
    pending: Option<CatalogJob>,
    updated: std::time::Instant,
}
impl Catalog {
    pub async fn standalone(config: Config, home: Option<&Path>) -> Self {
        let snapshot = load(&config, home, Mode::Update).await;
        Self {
            base: Arc::new(config),
            snapshot,
            home: home.map(Path::to_owned),
            pending: None,
            updated: std::time::Instant::now(),
        }
    }
    /// The catalog of a caller that will not poll [`Self::update`]: an expired list
    /// is refreshed before use, as [`Self::standalone`] does, instead of in a
    /// background job whose result nobody would apply. A failed refresh keeps the
    /// cached list.
    pub fn current(config: Config, home: Option<&Path>) -> Self {
        let base = Arc::new(config);
        let home = home.map(Path::to_owned);
        let snapshot = worker(base.clone(), home.clone(), Mode::Update)
            .join()
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        Self {
            base,
            home,
            snapshot,
            pending: None,
            updated: std::time::Instant::now(),
        }
    }
    /// The catalog of an interactive client: the cached list at once, and an
    /// expired one refreshed in the background for [`Self::update`] to apply.
    pub fn open(config: Config, home: Option<&Path>) -> Self {
        let base = Arc::new(config);
        let home = home.map(Path::to_owned);
        let snapshot = worker(base.clone(), home.clone(), Mode::Initial)
            .join()
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        let pending = snapshot
            .stale
            .then(|| worker(base.clone(), home.clone(), Mode::Update));
        Self {
            base,
            home,
            snapshot,
            pending,
            updated: std::time::Instant::now(),
        }
    }
    pub fn config(&self) -> Config {
        self.snapshot.resolve(&self.base)
    }
    pub fn reload(&mut self, directory: &Path) -> Result<Config, agentor_config::ConfigError> {
        let config = Config::discover(self.home.as_deref(), directory)?;
        *self = Self::open(config, self.home.as_deref());
        Ok(self.config())
    }
    pub fn observe(&self, session: &mut agentor_core::Session, name: &str) {
        let Some(p) = self.base.providers().get(name).filter(|p| p.discovery) else {
            return;
        };
        let Some(path) = self.home.as_deref().and_then(|home| cache_path(home, p)) else {
            return;
        };
        let path = limit_path(&path, session.model());
        session.on_context_limit(move |window| {
            let _ = save(&path, &window);
        });
    }
    pub fn update(&mut self) -> Option<Config> {
        if self.pending.is_none() && self.updated.elapsed() >= HOUR {
            self.pending = Some(worker(self.base.clone(), self.home.clone(), Mode::Update));
        }
        if !self.pending.as_ref()?.is_finished() {
            return None;
        }
        let next = self.pending.take()?.join().ok()?.ok()?;
        Some(self.apply(next))
    }

    pub fn refresh_blocking(&mut self) -> Option<Config> {
        if let Some(previous) = self.pending.take() {
            let _ = previous.join();
        }
        let next = worker(self.base.clone(), self.home.clone(), Mode::Force)
            .join()
            .ok()?
            .ok()?;
        Some(self.apply(next))
    }

    pub async fn refresh(&mut self) -> Config {
        // Finish any scheduled cache write before forcing fresh discovery.
        if self.pending.is_some() {
            while !self.pending.as_ref().is_some_and(|job| job.is_finished()) {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            let _ = self.update();
        }
        let next = load(&self.base, self.home.as_deref(), Mode::Force).await;
        self.apply(next)
    }

    fn apply(&mut self, mut next: Snapshot) -> Config {
        for (key, entry) in &self.snapshot.entries {
            if next.failed.contains(&key.0) {
                next.entries
                    .entry(key.clone())
                    .or_insert_with(|| entry.clone());
            }
        }
        self.updated = std::time::Instant::now();
        self.snapshot = next;
        self.config()
    }
}

pub(super) async fn workflow(config: Config) -> Config {
    let home = std::env::home_dir();
    load(&config, home.as_deref(), Mode::Update)
        .await
        .resolve(&config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[tokio::test]
    async fn snapshot_combines_aliases_without_changing_server_ids_and_survives_outage() {
        let home = tempfile::tempdir().unwrap();
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let path = home.path().join("config.toml");
        fs::write(
            &path,
            format!(
                r#"
            [providers.router]
            type='openai-compatible'
            base_url='http://{}/gateway/v1'
            api_key='private-fixture'
            [providers.router.models.small]
            id='org/family/model'
            context_window=500000
            edit_format='hashline'
            [agents.reader]
            model='router/org/family/model'
            instructions='Read.'
        "#,
                server.local_addr().unwrap()
            ),
        )
        .unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut bytes = [0; 2048];
            let n = stream.read(&mut bytes).unwrap();
            assert!(bytes[..n].starts_with(b"GET /gateway/v1/models "));
            let body = r#"{"data":[{"id":"org/family/model","context_window":872000,"max_output_tokens":128000},{"id":"other","context_length":4096,"max_output_tokens":256},{"id":"small","context_length":512,"max_output_tokens":64}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let base = Config::load(&path).unwrap();
        assert!(base.default_model().is_none());
        let cache = cache_path(home.path(), &base.providers()["router"]).unwrap();
        let mut catalog = Catalog::open(base, Some(home.path()));
        handle.join().unwrap();
        let config = catalog.config();
        assert_eq!(config.models().count(), 3);
        let (alias, format) = config.model("router/small").unwrap();
        assert_eq!(format, agentor_config::EditFormat::Hashline);
        assert_eq!(alias.context_window.unwrap().get(), 500000);
        assert_eq!(alias.max_output_tokens.unwrap().get(), 128000);
        assert_eq!(
            config
                .agent_profile("reader")
                .unwrap()
                .model()
                .unwrap()
                .context_window
                .unwrap()
                .get(),
            872000
        );
        assert!(
            !fs::read_to_string(&cache)
                .unwrap()
                .contains("private-fixture")
        );
        let offline = catalog.refresh().await;
        assert_eq!(catalog.snapshot.failed, ["router"]);
        assert_eq!(
            offline
                .model("router/other")
                .unwrap()
                .0
                .context_window
                .unwrap()
                .get(),
            4096
        );
        let mut p = config.providers()["router"].clone();
        p.api_key = agentor_config::ApiKeySource::Inline("other-account".into());
        assert_ne!(cache_path(home.path(), &p).unwrap(), cache);
    }

    #[tokio::test]
    async fn local_catalogs_do_not_apply_reference_metadata() {
        let home = tempfile::tempdir().unwrap();
        let config = Config::validate_text(
            Path::new("fixture.toml"),
            "[providers.local]\ntype = 'ollama'\n[providers.cpp]\ntype = 'llama-cpp'\n",
        )
        .unwrap();
        let cloud_only = ModelMetadata {
            window: NonZeroU32::new(12345),
            output: NonZeroU32::new(1000),
            tools: Some(false),
            ..Default::default()
        };
        let model = "same-id".to_owned();
        let index = Index {
            providers: BTreeMap::from([(
                "local".to_owned(),
                ModelList::from([(model.clone(), cloud_only)]),
            )]),
            apis: BTreeMap::new(),
        };
        save(
            &home.path().join(".cache/agentor/models/reference.json"),
            &index,
        )
        .unwrap();
        for provider in config.providers().values() {
            let path = cache_path(home.path(), provider).unwrap();
            save(
                &path,
                &ModelList::from([(model.clone(), ModelMetadata::default())]),
            )
            .unwrap();
        }
        let snapshot = load(&config, Some(home.path()), Mode::Initial).await;
        assert_eq!(snapshot.entries.len(), 2);
        assert!(
            snapshot.entries.values().all(|e| e.data.window.is_none()
                && e.data.output.is_none()
                && e.data.tools.is_none())
        );
    }

    #[test]
    fn catalog_cache_keeps_folders_and_discovered_profile_ids_separate() {
        let home = tempfile::tempdir().unwrap();
        let config = Config::validate_text(
            std::path::Path::new("fixture.toml"),
            r#"
            [providers.first]
            type = 'yandex-ai-studio'
            folder_id = 'folder-a'
            api_key = 'shared-token'
            [providers.second]
            type = 'yandex-ai-studio'
            folder_id = 'folder-b'
            api_key = 'shared-token'
            [agents.reader]
            model = 'first/deepseek'
            instructions = 'Read.'
        "#,
        )
        .unwrap();
        let providers = config.providers();
        assert_ne!(
            cache_path(home.path(), &providers["first"]),
            cache_path(home.path(), &providers["second"])
        );
        for (name, folder) in [("first", "folder-a"), ("second", "folder-b")] {
            seed(
                home.path(),
                &providers[name],
                &ModelList::from([(
                    format!("gpt://{folder}/deepseek/latest"),
                    ModelMetadata {
                        alias: Some("deepseek".into()),
                        window: NonZeroU32::new(12345),
                        ..Default::default()
                    },
                )]),
            );
        }
        let pin = |name: &str| format!("gpt://{name}/deepseek/latest");
        let resolved = Catalog::open(config, Some(home.path())).config();
        let (first, _) = resolved.model("first/deepseek").unwrap();
        let (second, _) = resolved.model("second/deepseek").unwrap();
        assert_eq!(first.id, pin("folder-a"));
        assert_eq!(second.id, pin("folder-b"));
        let reader = resolved.agent_profile("reader").unwrap().model().unwrap();
        assert!(std::ptr::eq(first, reader));
        assert_eq!(reader.context_window.unwrap().get(), 12345);
    }

    #[test]
    fn ambiguous_reference_is_not_guessed() {
        let models = ModelList::from([("same".into(), ModelMetadata::default())]);
        let index = Index {
            providers: BTreeMap::from([("one".into(), models.clone()), ("two".into(), models)]),
            apis: BTreeMap::from([
                ("one".to_owned(), "https://one.invalid/v1".to_owned()),
                ("two".to_owned(), "https://two.invalid/api/v1/".to_owned()),
            ]),
        };
        let config = Config::validate_text(
            Path::new("fixture.toml"),
            r#"
            [providers.one]
            type = 'openai-compatible'
            base_url = 'https://elsewhere.invalid/v1'
            api_key = 'k'
            [providers.custom]
            type = 'openai-compatible'
            base_url = 'https://elsewhere.invalid/v1'
            api_key = 'k'
            [providers.work]
            type = 'openai-compatible'
            base_url = 'https://two.invalid/api/v1'
            api_key = 'k'
        "#,
        )
        .unwrap();
        let lookup = |name: &str| reference(&index, name, &config.providers()[name], "same");
        // By the name of the connection.
        assert!(lookup("one").is_some());
        // An ID two providers share, at an address the index does not know.
        assert!(lookup("custom").is_none());
        // By the address the connection is served at, whatever its name.
        assert!(lookup("work").is_some());
    }
}
