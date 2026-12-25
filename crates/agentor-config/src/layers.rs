use std::{collections::BTreeMap, fs, io, path::Path};

use serde::Deserialize;
use toml::{Table, Value};

use crate::{Config, ConfigError, input, prompt::ProjectPrompts};

/// Sections that a project may not set, with the explanation shown when it does.
const USER_SECTIONS: [(&str, &str); 3] = [
    (
        "providers",
        "provider definitions are only allowed in the user config or with --config PATH",
    ),
    (
        "environment_control",
        "environment control is only allowed in the user config or with --config PATH",
    ),
    (
        "web_search",
        "web search settings are only allowed in the user config or with --config PATH",
    ),
];

pub(crate) fn load(home: Option<&Path>, directory: &Path) -> Result<Config, ConfigError> {
    let root = project_root(directory)?;
    let user = home.map(|home| home.join(".config/agentor/config.toml"));
    let shared = root.join(".agentor/config.toml");
    let local = root.join(".agentor/config.local.toml");
    let paths = [
        user.as_deref(),
        Some(shared.as_path()),
        Some(local.as_path()),
    ];
    let mut sources = Sources::new(user.as_deref().unwrap_or(&shared));
    let mut merged = Table::new();
    let mut loaded = false;
    for path in paths.into_iter().flatten() {
        let Some(contents) = read_optional(path)? else {
            agentor_diagnostics::debug!(event = "config_layer_missing", path = %path.display());
            continue;
        };
        agentor_diagnostics::info!(event = "config_layer_loaded", path = %path.display());
        let table = Table::deserialize(input::toml_deserializer(path, &contents)?)
            .map_err(|error| input::invalid_toml(path, &error))?;
        if Some(path) != user.as_deref()
            && let Some((field, message)) = USER_SECTIONS
                .into_iter()
                .find(|(field, _)| table.contains_key(*field))
        {
            return Err(ConfigError::InvalidField {
                path: path.to_owned(),
                field: field.to_owned(),
                message,
            });
        }
        merge(&mut merged, table, &mut Vec::new(), &mut sources, path);
        loaded = true;
    }
    if !loaded {
        return Err(ConfigError::NotFound {
            paths: paths.into_iter().flatten().map(Path::to_owned).collect(),
        });
    }
    input::decode(
        merged,
        &sources,
        Some(ProjectPrompts {
            root,
            user_config: user.as_deref(),
        }),
    )
}

/// Nearest project marker, or the starting directory for an unmarked tree.
pub fn project_root(directory: &Path) -> Result<&Path, ConfigError> {
    for ancestor in directory.ancestors() {
        for marker in [".git", ".agentor"] {
            let path = ancestor.join(marker);
            match fs::symlink_metadata(&path) {
                Ok(_) => return Ok(ancestor),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(read_error(&path, error)),
            }
        }
    }
    Ok(directory)
}

fn read_optional(path: &Path) -> Result<Option<String>, ConfigError> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => fs::read_to_string(path)
            .map(Some)
            .map_err(|error| read_error(path, error)),
        Ok(_) => Err(read_error(
            path,
            io::Error::other("expected a regular file"),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            _ => Err(read_error(path, error)),
        },
        Err(error) => Err(read_error(path, error)),
    }
}

fn read_error(path: &Path, source: io::Error) -> ConfigError {
    ConfigError::Read {
        path: path.to_owned(),
        source,
    }
}

pub(crate) struct Sources<'a> {
    fallback: &'a Path,
    fields: BTreeMap<Vec<String>, &'a Path>,
}

impl<'a> Sources<'a> {
    pub(crate) fn new(fallback: &'a Path) -> Self {
        Self {
            fallback,
            fields: BTreeMap::new(),
        }
    }

    pub(crate) fn path(&self, field: &[&str]) -> &'a Path {
        let mut field: Vec<_> = field.iter().map(|name| (*name).to_owned()).collect();
        while !field.is_empty() {
            if let Some(path) = self.fields.get(&field) {
                return path;
            }
            field.pop();
        }
        self.fallback
    }
}

fn merge<'a>(
    target: &mut Table,
    incoming: Table,
    field: &mut Vec<String>,
    sources: &mut Sources<'a>,
    path: &'a Path,
) {
    for (key, value) in incoming {
        field.push(key.clone());
        sources.fields.insert(field.clone(), path);
        match value {
            Value::Table(table) => {
                let entry = target
                    .entry(key)
                    .or_insert_with(|| Value::Table(Table::new()));
                if !entry.is_table() {
                    *entry = Value::Table(Table::new());
                }
                if let Value::Table(target) = entry {
                    merge(target, table, field, sources, path);
                }
            }
            value => {
                if matches!(target.insert(key, value), Some(Value::Table(_))) {
                    sources
                        .fields
                        .retain(|key, _| key.len() <= field.len() || !key.starts_with(field));
                }
            }
        }
        field.pop();
    }
}

#[cfg(test)]
#[test]
fn merging_replaces_arrays_whole_and_tracks_unambiguous_field_paths() {
    let global = Path::new("global.toml");
    let local = Path::new("local.toml");
    let mut sources = Sources::new(global);
    let mut target = Table::new();
    let base = "[agents.'review.check']\nitems = [1, 2]\nmodel = 'base'";
    let overlay = "[agents.'review.check']\nitems = [3]";
    for (path, input) in [(global, base), (local, overlay)] {
        merge(
            &mut target,
            input.parse().unwrap(),
            &mut Vec::new(),
            &mut sources,
            path,
        );
    }
    let agent = &target["agents"]["review.check"];
    assert_eq!(agent["items"].as_array().unwrap(), &[Value::Integer(3)]);
    assert_eq!(agent["model"].as_str(), Some("base"));
    assert_eq!(sources.path(&["agents", "review.check", "model"]), global);
    assert_eq!(sources.path(&["agents", "review.check", "items"]), local);
}
