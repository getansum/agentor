//! Operator-only account management. Only the global document may be edited.
//! Secrets never pass through command arguments or structured status reports.
use crate::{model_catalog, provider_setup};
use agentor_auth::{Account, Credential, RESOURCE};
use agentor_config::{ApiKeySource, Config, ProviderConfig};
use agentor_model::OpenAiCompatible;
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
    Yandex,
}
impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Opencodex => "opencodex",
            Self::Compatible => "openai-compatible",
            Self::Yandex => "yandex-ai-studio",
        }
    }
}
pub enum Method {
    ChatGpt,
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

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// A verified OAuth grant survives a catalog outage. For static credentials
/// the catalog request itself verifies the login before publication.
pub async fn login(options: Login<'_>) -> Result<Option<usize>> {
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
    let mut doc = Document::open()?;
    let url = if kind == Kind::OpenAi {
        RESOURCE
    } else {
        url.trim_end_matches('/')
    };
    let oauth = matches!(method, Method::ChatGpt);
    let yandex = kind == Kind::Yandex;
    let yandex_cli = matches!(method, Method::Yandex { .. });
    if yandex_cli && !yandex {
        return Err("yc sign-in requires the Yandex AI Studio provider".into());
    }
    if matches!(&method,Method::Key(s) if s.trim().is_empty()) {
        return Err("API key is empty".into());
    }
    if oauth && kind != Kind::OpenAi {
        return Err("ChatGPT requires the native OpenAI connection".into());
    }
    let managed = matches!(
        method,
        Method::ChatGpt | Method::Key(_) | Method::Yandex { .. }
    );
    let mut previous = None;
    if let Ok(old) = doc.provider(name) {
        let config = doc.config()?;
        let current = &config.providers()[name];
        if current.base_url.as_str().trim_end_matches('/') != url {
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
    }
    if yandex_cli {
        let profile = match &method {
            Method::Yandex { profile } => profile.as_deref(),
            _ => None,
        };
        return login_yandex(YandexLogin {
            doc,
            name,
            url,
            account,
            profile,
            folder,
            responses,
            previous,
        })
        .await;
    }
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
    p["type"] = value(kind.name());
    p["base_url"] = value(url);
    if yandex {
        p["folder_id"] = value(
            folder
                .filter(|folder| !folder.trim().is_empty())
                .ok_or("--folder is required for Yandex AI Studio without yc")?,
        );
    }
    p["protocol"] = value(if responses || kind == Kind::OpenAi {
        "responses"
    } else {
        "chat-completions"
    });
    match &method {
        Method::Anonymous => p["auth"] = value("none"),
        Method::Environment(var) => p["api_key_env"] = value(var),
        _ => set_account(
            p,
            account,
            &Account::new_id(),
            if oauth { "chatgpt" } else { "key" },
        ),
    }
    let config = doc.config()?;
    let p = &config.providers()[name];
    let credential = match method {
        Method::Key(key) => Some(Credential::key(key)),
        Method::ChatGpt => Some(agentor_auth::login(&host_id()?).await?),
        Method::Yandex { .. } => None,
        Method::Environment(var) if std::env::var(&var).unwrap_or_default().is_empty() => {
            return Err("The selected environment variable is empty".into());
        }
        _ => None,
    };
    let client = if let Some(c) = &credential {
        OpenAiCompatible::new(p.base_url.as_str(), Some(c.access()))?
    } else {
        provider_setup::connection(
            p.base_url.as_str(),
            &p.api_key,
            p.protocol,
            p.yandex.as_ref(),
        )?
    };
    let models = if oauth {
        None
    } else {
        Some(
            client
                .list_models()
                .await
                .ok_or("Could not verify GET /models. Check the URL and credentials.")?,
        )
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
        None => match client.list_models().await {
            Some(models) => models,
            None => return Ok(None),
        },
    };
    model_catalog::seed(&home()?, p, &models);
    Ok(Some(models.len()))
}

/// Signs in through the Yandex Cloud CLI, resolves the subscription folder and
/// publishes the connection only after the catalog request succeeds.
struct YandexLogin<'a> {
    doc: Document,
    name: &'a str,
    url: &'a str,
    account: &'a str,
    profile: Option<&'a str>,
    folder: Option<&'a str>,
    responses: bool,
    previous: Option<Account>,
}

async fn login_yandex(login: YandexLogin<'_>) -> Result<Option<usize>> {
    let YandexLogin {
        mut doc,
        name,
        url,
        account,
        profile,
        folder,
        responses,
        previous,
    } = login;
    let token = agentor_auth::yandex::token(profile, true).await?;
    let folder = match folder.map(str::trim).filter(|folder| !folder.is_empty()) {
        Some(folder) => folder.to_owned(),
        None => {
            let from_subscriptions = agentor_model::yandex::subscriptions(url, &token)
                .await
                .ok()
                .and_then(|subscriptions| {
                    subscriptions
                        .first()
                        .map(|subscription| subscription.folder_id.clone())
                });
            match from_subscriptions {
                Some(folder) => folder,
                None => agentor_auth::yandex::folder(profile)
                    .await?
                    .ok_or("No active AI Studio subscription or folder found. Pass --folder.")?,
            }
        }
    };
    let client = OpenAiCompatible::new(url, Some(&token))?.with_yandex(&folder)?;
    let models = client.list_models().await.ok_or(
        "Could not verify the Yandex AI Studio catalog. Check the folder, subscription and yc profile.",
    )?;

    if doc
        .data
        .get("providers")
        .is_some_and(|providers| !providers.is_table_like())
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
    p["type"] = value("yandex-ai-studio");
    p["base_url"] = value(url);
    p["folder_id"] = value(&folder);
    if let Some(profile) = profile {
        p["yc_profile"] = value(profile);
    }
    p["protocol"] = value(if responses {
        "responses"
    } else {
        "chat-completions"
    });
    set_account(p, account, &Account::new_id(), "yandex");

    let config = doc.config()?;
    let p = &config.providers()[name];
    let vault = stored(p)?;
    vault
        .save(Credential::yandex_cli(
            token,
            profile.map(str::to_owned),
            now().saturating_add(agentor_auth::yandex::TOKEN_TTL_SECONDS),
        ))
        .await?;
    if let Err(error) = doc.save() {
        let _ = vault.logout().await;
        return Err(error);
    }
    if let Some(old) = previous
        && old.logout().await.is_err()
    {
        return Err("Connected; previous credential cleanup failed".into());
    }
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
            status = match provider_setup::connection(
                p.base_url.as_str(),
                &p.api_key,
                p.protocol,
                p.yandex.as_ref(),
            ) {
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
        let updated = catalog.update(true).ok_or("Catalog refresh failed")?;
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
                || matches!(m.api_key, ApiKeySource::Disconnected)
            {
                return None;
            }
            Some(Model {
                name: name.to_owned(),
                id: if m.yandex.is_some() {
                    m.alias.clone()
                } else {
                    m.id.clone()
                },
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
    let mut doc = Document::open()?;
    if !doc.data.contains_key("defaults") {
        doc.data["defaults"] = Item::Table(Table::new());
    }
    doc.data["defaults"]["model"] = value(key);
    doc.save()
}
