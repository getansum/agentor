//! Operator-only account management. Only the global document may be edited.
//! Secrets never pass through command arguments or structured status reports.
use crate::{model_catalog, provider_setup};
use agentor_auth::{Account, Credential, RESOURCE};
pub use agentor_config::Protocol;
use agentor_config::{ApiKeySource, Config, ProviderConfig};
use serde::Serialize;
use std::{
    error::Error,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
use toml_edit::{DocumentMut, Item, Table, value};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
fn home() -> Result<PathBuf> {
    std::env::home_dir()
        .filter(|p| p.is_absolute())
        .ok_or_else(|| "User home is unavailable".into())
}
fn path() -> Result<PathBuf> {
    Ok(home()?.join(".config/agentor/config.toml"))
}
pub fn needs_setup() -> Result<bool> {
    let doc = Document::open()?;
    Ok(doc
        .data
        .get("providers")
        .and_then(Item::as_table_like)
        .is_none_or(|providers| {
            providers.iter().all(|(_, p)| {
                p.get("auth").and_then(Item::as_str) == Some("stored") && p.get("account").is_none()
            })
        }))
}

struct Document {
    path: PathBuf,
    original: Option<String>,
    data: DocumentMut,
}
impl Document {
    fn open() -> Result<Self> {
        let path = path()?;
        let original = match fs::read_to_string(&path) {
            Ok(s) => Some(s),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let data = original
            .as_deref()
            .unwrap_or_default()
            .parse()
            .map_err(|_| "Invalid global TOML")?;
        Ok(Self {
            path,
            original,
            data,
        })
    }
    fn config(&self) -> Result<Config> {
        Ok(Config::validate_text(&self.path, &self.data.to_string())?)
    }
    fn provider(&self, name: &str) -> Result<&Item> {
        self.data
            .get("providers")
            .and_then(|v| v.get(name))
            .ok_or_else(|| "Unknown provider".into())
    }
    fn save(&self) -> Result<()> {
        self.config()?;
        let dir = self.path.parent().ok_or("Invalid configuration path")?;
        fs::create_dir_all(dir)?;
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("config.lock"))?;
        lock.try_lock()
            .map_err(|_| "Another command is updating the configuration")?;
        if self.path.is_symlink()
            || match &self.original {
                Some(old) => fs::read_to_string(&self.path)? != *old,
                None => self.path.try_exists()?,
            }
        {
            return Err(
                "Configuration changed or is a symlink; retry with the original file".into(),
            );
        }
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.write_all(self.data.to_string().as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path)?;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    OpenAi,
    Opencodex,
    Compatible,
    Zai,
    Yandex,
    Ollama,
    LlamaCpp,
}
impl Kind {
    pub fn config_kind(self) -> agentor_config::ProviderKind {
        use agentor_config::ProviderKind;
        match self {
            Self::OpenAi => ProviderKind::OpenAi,
            Self::Opencodex | Self::Compatible | Self::Zai => ProviderKind::OpenAiCompatible,
            Self::Yandex => ProviderKind::YandexAiStudio,
            Self::Ollama => ProviderKind::Ollama,
            Self::LlamaCpp => ProviderKind::LlamaCpp,
        }
    }

    /// Default name of a new connection of this kind.
    pub fn name(self) -> &'static str {
        match self {
            Self::Opencodex => "opencodex",
            _ => self.config_type(),
        }
    }

    /// Value of the connection's `type` field; it parses back to [`Self::config_kind`].
    fn config_type(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Opencodex | Self::Compatible | Self::Zai => "openai-compatible",
            Self::Yandex => "yandex-ai-studio",
            Self::Ollama => "ollama",
            Self::LlamaCpp => "llama-cpp",
        }
    }

    /// Official GLM Coding Plan Chat Completions endpoint.
    pub const ZAI_CODING_URL: &'static str = "https://api.z.ai/api/coding/paas/v4";

    fn login_protocol(self, responses: bool) -> Result<&'static str> {
        use agentor_config::Protocol;
        match (self.config_kind().local_protocol(), responses) {
            (Some(_), true) => Err("Local providers do not support Responses".into()),
            (Some(Protocol::OllamaNative), false) => Ok("ollama-native"),
            _ if responses || self == Self::OpenAi => Ok("responses"),
            _ => Ok("chat-completions"),
        }
    }
}
pub enum Method {
    ChatGpt,
    Zai,
    Key(String),
    Environment(String),
    Anonymous,
    Yandex { profile: Option<String> },
}
pub struct Login<'a> {
    pub name: &'a str,
    pub kind: Kind,
    pub url: &'a str,
    pub account: &'a str,
    pub method: Method,
    pub responses: bool,
    pub folder: Option<&'a str>,
}

/// Models offered by the browser sign-in before the catalog is reachable.
/// Z.ai accepts only low/high/max on GLM-5.4/5.3; the picker offers exactly those.
/// No effort is pinned: without the parameter the API reasons at `max`, and the
/// user chooses the level in the UI.
fn zai_models() -> Table {
    let mut models = Table::new();
    for id in ["glm-5.4", "glm-5.3", "glm-5.3-flash"] {
        let mut model = Table::new();
        model["id"] = value(id);
        model["reasoning_efforts"] = value(toml_edit::Array::from_iter([
            toml_edit::Value::from("low"),
            toml_edit::Value::from("high"),
            toml_edit::Value::from("max"),
        ]));
        models[id] = Item::Table(model);
    }
    models
}

fn host_id() -> Result<String> {
    let dir = home()?.join(".config/agentor");
    fs::create_dir_all(&dir)?;
    let path = dir.join("host-id");
    if !path.try_exists()? {
        let mut file = tempfile::NamedTempFile::new_in(&dir)?;
        write!(file, "urn:uuid:{}", Account::new_id())?;
        file.persist_noclobber(&path)?;
    }
    let id = fs::read_to_string(path)?;
    if id.len() != 45
        || !id.starts_with("urn:uuid:")
        || !id[9..].bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
    {
        return Err("Invalid Agentor host ID".into());
    }
    Ok(id)
}

fn set_account(p: &mut Item, name: &str, id: &str, kind: &str) {
    p["auth"] = value("stored");
    p["account"] = value(name);
    if p.get("accounts").is_none() {
        p["accounts"] = if p.is_inline_table() {
            value(toml_edit::InlineTable::new())
        } else {
            Item::Table(Table::new())
        };
    }
    p["accounts"][name] = value(format!("{kind}:{id}"));
}
fn stored(p: &ProviderConfig) -> Result<Account> {
    let ApiKeySource::Stored { id, .. } = &p.api_key else {
        return Err("Not a stored account".into());
    };
    Ok(Account::new(id, p.base_url.as_str())?)
}
fn label(s: &str) -> Result<()> {
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    {
        return Err("Use letters, digits, dots, underscores or hyphens for names".into());
    }
    Ok(())
}

pub(crate) fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// A verified OAuth grant survives a catalog outage. For static credentials
/// the catalog request itself verifies the login before publication.
pub async fn login(options: Login<'_>) -> Result<Option<usize>> {
    login_inner(options, None).await
}

/// Runs login and supplies the ChatGPT authorization URL to the caller.
pub async fn login_with_url(
    options: Login<'_>,
    ready: impl FnOnce(&str) + 'static,
) -> Result<Option<usize>> {
    login_inner(options, Some(Box::new(ready))).await
}

type AuthorizationUrlHandler = Box<dyn FnOnce(&str)>;

async fn login_inner(
    options: Login<'_>,
    ready: Option<AuthorizationUrlHandler>,
) -> Result<Option<usize>> {
    let Login {
        name,
        kind,
        url,
        account,
        method,
        responses,
        folder,
    } = options;
    label(name)?;
    label(account)?;
    let protocol = kind.login_protocol(responses)?;
    let url = if kind == Kind::OpenAi {
        RESOURCE
    } else if url.is_empty() {
        kind.config_kind().local_default_base_url().unwrap_or(url)
    } else {
        url.trim_end_matches('/')
    };
    let mut doc = Document::open()?;
    let oauth = matches!(method, Method::ChatGpt);
    let zai_oauth = matches!(method, Method::Zai);
    if matches!(&method,Method::Key(s) if s.trim().is_empty()) {
        return Err("API key is empty".into());
    }
    if oauth && kind != Kind::OpenAi {
        return Err("ChatGPT requires the native OpenAI connection".into());
    }
    if zai_oauth && (kind != Kind::Zai || url != Kind::ZAI_CODING_URL || responses) {
        return Err(
            "z.ai sign-in requires the official Coding Plan endpoint and Chat Completions".into(),
        );
    }
    let managed = matches!(
        method,
        Method::ChatGpt | Method::Zai | Method::Key(_) | Method::Yandex { .. }
    );
    let mut previous = None;
    let mut existing = None;
    if let Ok(old) = doc.provider(name) {
        let config = doc.config()?;
        let current = &config.providers()[name];
        if current.kind != kind.config_kind()
            || current.base_url.as_str().trim_end_matches('/') != url
        {
            return Err(
                "This name belongs to a different URL. Choose another connection name.".into(),
            );
        }
        if matches!(current.api_key, ApiKeySource::Inline(_)) {
            return Err(
                "Cannot replace an inline key until credential storage is available".into(),
            );
        }
        if !managed
            || !matches!(
                current.api_key,
                ApiKeySource::Stored { .. } | ApiKeySource::Disconnected
            )
        {
            return Err("Connection already exists; choose another name".into());
        }
        if let Some(id) = old
            .get("accounts")
            .and_then(|a| a.get(account))
            .and_then(Item::as_str)
        {
            previous = Some(Account::new(id, current.base_url.as_str())?);
        }
        existing = Some(current.clone());
    }
    let setup =
        provider_setup::prepare_login(kind.config_kind(), url, &method, folder, existing.as_ref())
            .await?;
    if doc
        .data
        .get("providers")
        .is_some_and(|p| !p.is_table_like())
    {
        return Err("Invalid providers table".into());
    }
    if !doc.data.contains_key("providers") {
        doc.data["providers"] = Item::Table(Table::new());
    }
    if doc.data["providers"].get(name).is_none() {
        doc.data["providers"][name] = Item::Table(Table::new());
    }
    let p = &mut doc.data["providers"][name];
    p["type"] = value(kind.config_type());
    p["base_url"] = value(url);
    setup.apply(p);
    p["protocol"] = value(protocol);
    if zai_oauth && p.get("models").is_none() {
        p["models"] = Item::Table(zai_models());
    }
    match &method {
        Method::Anonymous => p["auth"] = value("none"),
        Method::Environment(var) => p["api_key_env"] = value(var),
        _ => set_account(
            p,
            account,
            &Account::new_id(),
            setup.account_namespace().unwrap_or(if oauth {
                "chatgpt"
            } else if zai_oauth {
                "zai"
            } else {
                "key"
            }),
        ),
    }
    let config = doc.config()?;
    let p = &config.providers()[name];
    let credential = match method {
        Method::Key(key) => Some(Credential::key(key)),
        Method::ChatGpt => Some(if let Some(ready) = ready {
            agentor_auth::login_with_url(&host_id()?, ready).await?
        } else {
            agentor_auth::login(&host_id()?).await?
        }),
        Method::Zai => {
            let business = if let Some(ready) = ready {
                agentor_auth::zai::login_with_url(ready).await?
            } else {
                agentor_auth::zai::login().await?
            };
            Some(Credential::zai(business))
        }
        Method::Yandex { .. } => setup.into_credential(),
        Method::Environment(var) if std::env::var(&var).unwrap_or_default().is_empty() => {
            return Err("The selected environment variable is empty".into());
        }
        _ => None,
    };
    let ephemeral = if zai_oauth {
        Some(
            credential
                .as_ref()
                .ok_or("Missing z.ai credentials")?
                .zai_token()
                .await?,
        )
    } else {
        None
    };
    let client = provider_setup::connection(
        p,
        ephemeral
            .as_deref()
            .or_else(|| credential.as_ref().map(Credential::access)),
    )?;
    let models = if zai_oauth {
        client.list_models().await
    } else if oauth {
        None
    } else {
        Some(client.list_models().await.ok_or(
            "Could not verify the provider catalog. Check the connection settings and credentials.",
        )?)
    };
    let saved = if let Some(c) = credential {
        let vault = stored(p)?;
        vault.save(c).await?;
        Some(vault)
    } else {
        None
    };
    if let Err(e) = doc.save() {
        if let Some(account) = saved {
            let _ = account.logout().await;
        }
        return Err(e);
    }
    if let Some(old) = previous
        && old.logout().await.is_err()
    {
        return Err("Connected; previous credential cleanup failed".into());
    }
    let models = match models {
        Some(models) => models,
        None if zai_oauth => return Ok(None),
        None => match client.list_models().await {
            Some(models) => models,
            None => return Ok(None),
        },
    };
    model_catalog::seed(&home()?, p, &models);
    Ok(Some(models.len()))
}

/// Upgrade the global document offline. Each fresh record is read back by
/// Account::save before we atomically publish the references in TOML.
pub async fn secure_inline_keys() -> Result<()> {
    let mut doc = Document::open()?;
    if !doc
        .data
        .get("providers")
        .and_then(Item::as_table_like)
        .is_some_and(|providers| {
            providers
                .iter()
                .any(|(_, row)| row.get("api_key").is_some())
        })
    {
        return Ok(());
    }
    let config = doc.config()?;
    let mut pending = Vec::new();
    for (name, p) in config.providers() {
        if let ApiKeySource::Inline(key) = &p.api_key {
            let row = &mut doc.data["providers"][name];
            row.as_table_like_mut()
                .ok_or("Invalid provider")?
                .remove("api_key");
            set_account(row, "default", &Account::new_id(), "key");
            pending.push((name, Credential::key(key.to_string())));
        }
    }
    let updated = doc.config()?;
    let mut saved = Vec::new();
    let result: Result<()> = async {
        for (name, c) in pending {
            let p = &updated.providers()[name];
            let account = stored(p)?;
            saved.push(account.clone());
            account.save(c).await?;
            model_catalog::copy_cache(&home()?, &config.providers()[name], p);
        }
        doc.save()
    }
    .await;
    if let Err(e) = result {
        for a in saved {
            let _ = a.logout().await;
        }
        return Err(e);
    }
    Ok(())
}

pub fn switch(name: &str, account: &str) -> Result<()> {
    let mut doc = Document::open()?;
    doc.provider(name)?
        .get("accounts")
        .and_then(|a| a.get(account))
        .ok_or("Unknown account")?;
    doc.data["providers"][name]["account"] = value(account);
    if !stored(&doc.config()?.providers()[name])?.exists()? {
        return Err("Sign in again".into());
    }
    doc.save()
}

pub async fn logout(name: &str, selected: Option<&str>) -> Result<bool> {
    let mut doc = Document::open()?;
    let config = doc.config()?;
    let row = doc.provider(name)?;
    let active = row.get("account").and_then(Item::as_str);
    let account = selected.or(active).ok_or("No active stored account")?;
    let id = row
        .get("accounts")
        .and_then(|a| a.get(account))
        .and_then(Item::as_str)
        .ok_or("Unknown account")?;
    let vault = Account::new(id, config.providers()[name].base_url.as_str())?;
    let is_active = active == Some(account);
    let account = account.to_owned();
    let row = &mut doc.data["providers"][name];
    row["accounts"]
        .as_table_like_mut()
        .ok_or("Invalid accounts")?
        .remove(&account);
    if is_active {
        row.as_table_like_mut()
            .ok_or("Invalid provider")?
            .remove("account");
    }
    doc.config()?;
    let revoked = vault.logout().await?;
    doc.save()?;
    Ok(revoked)
}

#[derive(Serialize)]
pub struct Status {
    pub provider: String,
    pub account: String,
    pub method: String,
    pub status: String,
}
pub async fn list(check: bool) -> Result<Vec<Status>> {
    let doc = Document::open()?;
    if doc.original.is_none() {
        return Ok(vec![]);
    }
    let config = doc.config()?;
    let mut rows = vec![];
    for (name, p) in config.providers() {
        let mut add = |account: &str, method: &str, status: &str| {
            rows.push(Status {
                provider: name.clone(),
                account: account.into(),
                method: method.into(),
                status: status.into(),
            })
        };
        let mut status = "configured";
        if check {
            status = match provider_setup::connection(p, None) {
                Ok(client) if client.list_models().await.is_some() => "connected",
                _ => "unavailable",
            };
        }
        match &p.api_key {
            ApiKeySource::Inline(_) => add("-", "inline", status),
            ApiKeySource::Env(_) => add("-", "environment", status),
            ApiKeySource::Anonymous => add("-", "none", status),
            _ => {
                let row = doc.provider(name)?;
                if let Some(accounts) = row.get("accounts").and_then(Item::as_table_like) {
                    for (key, id) in accounts.iter() {
                        let id = id.as_str().ok_or("Invalid account")?;
                        let state = if !Account::new(id, p.base_url.as_str())?.exists()? {
                            "missing"
                        } else if row.get("account").and_then(Item::as_str) == Some(key) {
                            if check { status } else { "active" }
                        } else {
                            "inactive"
                        };
                        add(
                            key,
                            if id.starts_with("chatgpt:") {
                                "ChatGPT"
                            } else if id.starts_with("zai:") {
                                "z.ai Coding Plan"
                            } else if id.starts_with("yandex:") {
                                "Yandex AI Studio"
                            } else {
                                "API key"
                            },
                            state,
                        );
                    }
                }
                if matches!(p.api_key, ApiKeySource::Disconnected) {
                    add("-", "stored", "disconnected");
                }
            }
        }
    }
    Ok(rows)
}

#[derive(Serialize)]
pub struct Model {
    pub name: String,
    pub id: String,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
}
pub fn models(directory: &Path, filter: Option<&str>, refresh: bool) -> Result<Vec<Model>> {
    let home = home()?;
    if filter.is_none() && !path()?.try_exists()? {
        return Ok(vec![]);
    }
    let config = Config::discover(Some(&home), directory)?;
    if filter.is_some_and(|name| !config.providers().contains_key(name)) {
        return Err("Unknown provider".into());
    }
    let mut catalog = model_catalog::Catalog::open(config, Some(&home));
    let config = if refresh {
        let updated = catalog.refresh_blocking().ok_or("Catalog refresh failed")?;
        if let Some(name) = catalog
            .snapshot
            .failed
            .iter()
            .find(|name| filter.is_none_or(|p| p == name.as_str()))
        {
            return Err(format!("Could not refresh {name}. Run agentor auth status or omit --refresh to use the cache.").into());
        }
        updated
    } else {
        catalog.config()
    };
    Ok(config
        .models()
        .filter_map(|name| {
            let (m, _) = config.model(name)?;
            if filter.is_some_and(|p| p != m.provider_name)
                || matches!(
                    config.providers()[&m.provider_name].api_key,
                    ApiKeySource::Disconnected
                )
            {
                return None;
            }
            Some(Model {
                name: name.to_owned(),
                id: m.id.clone(),
                context_window: m.context_window.map(|n| n.get()),
                max_output_tokens: m.max_output_tokens.map(|n| n.get()),
            })
        })
        .collect())
}
pub fn set_default(directory: &Path, key: &str) -> Result<()> {
    if !models(directory, None, false)?
        .iter()
        .any(|m| m.name == key)
    {
        return Err("Unknown model. Run agentor models".into());
    }
    save_default(Document::open()?, key)
}

fn save_default(mut doc: Document, key: &str) -> Result<()> {
    if !doc.data.contains_key("defaults") {
        doc.data["defaults"] = Item::Table(Table::new());
    }
    doc.data["defaults"]["model"] = value(key);
    doc.save()
}

/// Readiness of the global profile. The startup check never contacts a provider.
pub struct Setup {
    pub ready: bool,
    pub connected: bool,
    pub models: Vec<String>,
}

fn has_credential(p: &ProviderConfig) -> bool {
    match &p.api_key {
        ApiKeySource::Disconnected => false,
        ApiKeySource::Stored { id, .. } => Account::new(id, p.base_url.as_str())
            .and_then(|account| account.exists())
            .unwrap_or(false),
        ApiKeySource::Env(var) => std::env::var(var).is_ok_and(|s| !s.is_empty()),
        ApiKeySource::Inline(_) | ApiKeySource::Anonymous => true,
    }
}

pub async fn setup(refresh: bool) -> Result<Setup> {
    setup_profile(Document::open()?, &home()?, refresh).await
}

async fn setup_profile(doc: Document, home: &Path, refresh: bool) -> Result<Setup> {
    if doc
        .data
        .get("providers")
        .is_none_or(|p| p.as_table_like().is_some_and(|t| t.is_empty()))
    {
        return Ok(Setup {
            ready: false,
            connected: false,
            models: vec![],
        });
    }
    let config = doc.config()?;
    let connected = config.providers().values().any(has_credential);
    let ready = config
        .default_model()
        .is_some_and(|m| has_credential(&config.providers()[&m.provider_name]));
    if !connected || (ready && !refresh) {
        return Ok(Setup {
            ready,
            connected,
            models: vec![],
        });
    }
    let snapshot = model_catalog::for_setup(&config, home, refresh).await;
    let config = snapshot.resolve(&config);
    let models = config
        .models()
        .filter(|name| {
            config.model(name).is_some_and(|(m, _)| {
                has_credential(&config.providers()[&m.provider_name])
                    && snapshot.check_compatible(&config, m).is_ok()
            })
        })
        .map(str::to_owned)
        .collect();
    Ok(Setup {
        ready,
        connected,
        models,
    })
}

/// Persist a model from the global catalog without doing another network check.
pub async fn finish_setup(key: &str) -> Result<()> {
    let doc = Document::open()?;
    let config = doc.config()?;
    let snapshot = model_catalog::for_setup(&config, &home()?, false).await;
    let config = snapshot.resolve(&config);
    let (model, _) = config
        .model(key)
        .ok_or("The selected model is no longer available")?;
    if !has_credential(&config.providers()[&model.provider_name]) {
        return Err("The selected model's provider is disconnected".into());
    }
    snapshot.check_compatible(&config, model)?;
    save_default(doc, key)
}

#[cfg(test)]
mod tests {
    use super::{Document, Kind, setup_profile};

    #[tokio::test]
    async fn setup_reads_saved_offline_configuration_without_discovery() {
        let home = tempfile::tempdir().unwrap();
        let doc = |text: &str| Document {
            path: home.path().join("config.toml"),
            original: Some(text.to_owned()),
            data: text.parse().unwrap(),
        };
        let blank = setup_profile(doc(""), home.path(), false).await.unwrap();
        assert!(!blank.ready && !blank.connected && blank.models.is_empty());

        let provider =
            "[providers.local]\ntype = 'ollama'\nbase_url = 'http://127.0.0.1:1'\nauth = 'none'\n";
        let pending = setup_profile(doc(provider), home.path(), false)
            .await
            .unwrap();
        assert!(!pending.ready && pending.connected && pending.models.is_empty());

        let saved = format!("{provider}\n[defaults]\nmodel = 'local/fixture'\n");
        let ready = setup_profile(doc(&saved), home.path(), false)
            .await
            .unwrap();
        assert!(ready.ready && ready.connected);
    }

    #[test]
    fn local_logins_use_the_provider_protocol_and_reject_responses() {
        for (kind, expected) in [
            (Kind::Ollama, "ollama-native"),
            (Kind::LlamaCpp, "chat-completions"),
        ] {
            assert_eq!(kind.login_protocol(false).unwrap(), expected);
            assert!(kind.login_protocol(true).is_err());
        }
    }

    /// Z.ai accepts only low/high/max on GLM-5.4/5.3; the sign-in models list
    /// exactly those. No level is pinned: the user picks it in the UI, and
    /// "Default" means sending nothing, which the API treats as `max`.
    #[test]
    fn zai_models_offer_only_supported_levels_and_pin_no_effort() {
        use super::zai_models;
        let models = zai_models();
        assert_eq!(models.len(), 3);
        for id in ["glm-5.4", "glm-5.3", "glm-5.3-flash"] {
            let model = models[id].as_table().unwrap();
            assert_eq!(model["id"].as_str(), Some(id));
            assert!(model.get("reasoning_effort").is_none(), "{id}");
            let levels: Vec<&str> = model["reasoning_efforts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|level| level.as_str().unwrap())
                .collect();
            assert_eq!(levels, ["low", "high", "max"], "{id}");
        }
    }
}
