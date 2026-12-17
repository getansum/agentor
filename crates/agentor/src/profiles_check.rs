use std::{
    io::{self, Write},
    path::Path,
};

use agentor_runtime::application::{ConfigError, profiles};
use thiserror::Error;

#[derive(Debug, Error)]
pub(crate) enum ProfilesListError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("could not write agent profiles: {0}")]
    Write(#[from] io::Error),
}

/// Loads the configuration before writing any output, then writes each name and
/// model ID separated by a tab in profile name order. An empty list writes nothing.
pub(crate) fn list(path: &Path, output: &mut impl Write) -> Result<(), ProfilesListError> {
    for profile in profiles(path)? {
        writeln!(output, "{}\t{}", profile.name, profile.model)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    const CONFIG: &str = r#"
[defaults]
model = "example/default"
[providers.example]
type = "openai-compatible"
base_url = "https://private.example/v1"
api_key_env = "PRIVATE_KEY_NAME"
[providers.example.models.default]
id = "default-model-id"
[providers.example.models.review]
id = "review-model-id"
"#;

    #[test]
    fn lists_only_names_and_model_ids_in_name_order() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("agentor.toml");
        fs::write(
            &path,
            CONFIG.to_owned()
                + r#"
[agents.zeta]
model = "example/default"
instructions = "Private instruction for zeta"
[agents."A reviewer"]
model = "example/review"
instructions = "Private instruction for A reviewer"
"#,
        )?;

        let mut output = Vec::new();
        list(&path, &mut output)?;
        assert_eq!(
            output,
            b"A reviewer\treview-model-id\nzeta\tdefault-model-id\n"
        );
        Ok(())
    }

    #[test]
    fn writes_nothing_without_named_profiles() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("agentor.toml");
        fs::write(&path, CONFIG)?;

        let mut output = Vec::new();
        list(&path, &mut output)?;
        assert!(output.is_empty());
        Ok(())
    }

    #[test]
    fn writes_nothing_if_any_profile_is_invalid() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("agentor.toml");
        fs::write(
            &path,
            CONFIG.to_owned()
                + r#"
[agents.first]
model = "example/review"
instructions = "Private instruction for first"
[agents.last]
model = "example/missing"
instructions = "Private instruction for last"
"#,
        )?;

        let mut output = Vec::new();
        assert!(matches!(
            list(&path, &mut output),
            Err(ProfilesListError::Config(ConfigError::InvalidField { field, .. }))
                if field == "agents.last.model"
        ));
        assert!(output.is_empty());
        Ok(())
    }
}
