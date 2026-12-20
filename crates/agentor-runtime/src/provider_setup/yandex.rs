//! Operator setup specific to the Yandex AI Studio adapter.
use agentor_auth::{Credential, yandex};
use agentor_config::ProviderConfig;
use toml_edit::{Item, value};

use crate::auth::Method;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(super) struct Prepared {
    folder: String,
    pub(super) credential: Option<Credential>,
}

impl Prepared {
    pub(super) fn apply(&self, provider: &mut Item) {
        provider["folder_id"] = value(&self.folder);
        if let Some(table) = provider.as_table_like_mut() {
            table.remove("yc_profile");
        }
    }
}

pub(super) async fn prepare(
    url: &str,
    method: &Method,
    requested: Option<&str>,
    current: Option<&ProviderConfig>,
) -> Result<Prepared> {
    let existing = current.and_then(|p| p.yandex.as_ref());
    let folder = pinned_folder(existing.map(|p| p.folder_id.as_ref()), requested)?;
    let (folder, credential) = match method {
        Method::Yandex { profile } => {
            yandex::validate_managed_url(url)?;
            let profile = match profile
                .as_deref()
                .or_else(|| existing.and_then(|p| p.yc_profile.as_deref()))
            {
                Some(profile) => yandex::resolve_profile(Some(profile)).await?,
                None => yandex::resolve_profile(None).await?,
            };
            let token = yandex::token(Some(&profile), true).await?;
            let expires = crate::auth::now().saturating_add(yandex::TOKEN_TTL_SECONDS);
            let folder = match folder {
                Some(folder) => folder.to_owned(),
                None => discover_folder(url, &token, &profile).await?,
            };
            (
                folder,
                Some(Credential::yandex_cli(token, Some(profile), expires)),
            )
        }
        Method::Key(_) | Method::Environment(_) => (
            folder
                .ok_or("--folder is required for Yandex AI Studio without yc")?
                .to_owned(),
            None,
        ),
        _ => return Err("Yandex AI Studio subscriptions require a user IAM token".into()),
    };
    Ok(Prepared { folder, credential })
}

fn pinned_folder<'a>(
    existing: Option<&'a str>,
    requested: Option<&'a str>,
) -> Result<Option<&'a str>> {
    let requested = requested.map(str::trim).filter(|folder| !folder.is_empty());
    if let Some(folder) = requested
        && !folder
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return Err("Invalid Yandex Cloud folder ID".into());
    }
    if let (Some(existing), Some(requested)) = (existing, requested)
        && existing != requested
    {
        return Err(
            "This connection is pinned to a different folder. Choose another connection name."
                .into(),
        );
    }
    Ok(existing.or(requested))
}

async fn discover_folder(url: &str, token: &str, profile: &str) -> Result<String> {
    let subscriptions = agentor_model::yandex::subscriptions(url, token).await;
    if let Ok(rows) = &subscriptions {
        let folders: std::collections::BTreeSet<_> =
            rows.iter().map(|row| row.folder_id.as_str()).collect();
        let mut folders = folders.into_iter();
        if let Some(folder) = folders.next() {
            if folders.next().is_some() {
                return Err("Multiple subscription folders found. Pass --folder.".into());
            }
            return Ok(folder.to_owned());
        }
    }
    if let Some(folder) = yandex::folder(Some(profile)).await? {
        return Ok(folder);
    }
    subscriptions?;
    Err("No subscription or profile folder found. Pass --folder.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_folder_is_fixed_even_when_adding_another_account() {
        assert_eq!(
            pinned_folder(Some("folder-a"), None).unwrap(),
            Some("folder-a")
        );
        assert_eq!(
            pinned_folder(Some("folder-a"), Some("folder-a")).unwrap(),
            Some("folder-a")
        );
        assert!(pinned_folder(Some("folder-a"), Some("folder-b")).is_err());
    }

    #[tokio::test]
    async fn managed_login_rejects_nonofficial_destination_before_starting_yc() {
        let result = prepare(
            "http://localhost/v1",
            &Method::Yandex { profile: None },
            Some("fixture"),
            None,
        )
        .await;
        assert!(
            result.is_err_and(|error| error.downcast_ref::<agentor_auth::AuthError>().is_some())
        );
    }
}
