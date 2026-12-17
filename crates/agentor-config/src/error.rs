use std::{io, path::PathBuf};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("{path}: could not read configuration: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{path}: invalid TOML at byte {offset}")]
    InvalidToml { path: PathBuf, offset: usize },
    #[error(
        "no configuration files found (searched {paths:?}); create a user config or use --config PATH"
    )]
    NotFound { paths: Vec<PathBuf> },
    #[error("{path}: {field}: {message}")]
    InvalidField {
        path: PathBuf,
        field: String,
        message: &'static str,
    },
    #[error(
        "{path}: prompts.system ({system:?}) and prompts.sections.coding ({coding:?}) cannot be used together"
    )]
    PromptConflict {
        path: PathBuf,
        system: PathBuf,
        coding: PathBuf,
    },
    #[error(
        "{system_config}: prompts.system conflicts with prompts.sections.coding in {coding_config}"
    )]
    LayeredPromptConflict {
        system_config: PathBuf,
        coding_config: PathBuf,
    },
    #[error(
        "{system_config}: prompts.system ({system:?}) conflicts with prompts.sections.interaction ({interaction:?}) in {section_config}"
    )]
    InteractionConflict {
        system_config: Box<std::path::Path>,
        system: PathBuf,
        section_config: Box<std::path::Path>,
        interaction: PathBuf,
    },
    #[error("{path}: {field} conflicts with {other_field} in {other_path}")]
    SectionConflict {
        path: PathBuf,
        field: &'static str,
        other_path: PathBuf,
        other_field: &'static str,
    },
    #[error("{path}: {field}: {file:?}: {source}")]
    PromptFile {
        path: PathBuf,
        field: &'static str,
        file: PathBuf,
        #[source]
        source: PromptFileError,
    },
}

/// Ошибка чтения файла инструкций без раскрытия его содержимого.
#[derive(Debug, Error)]
pub enum PromptFileError {
    #[error("could not read prompt file: {0}")]
    Read(#[from] io::Error),
    #[error("expected a regular file")]
    NotRegularFile,
    #[error("project prompt file must be inside the project and cannot be the user configuration")]
    OutsideProject,
    #[error("prompt file exceeds the {limit}-byte limit")]
    TooLarge { limit: u64 },
    #[error("prompt file is not valid UTF-8")]
    InvalidUtf8,
}
