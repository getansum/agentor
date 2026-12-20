//! User consent is shared by clients, outside both project config and erasable reports.
use crate::Mode;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

pub const WARNING: &str = "Full may store prompts, files, tool output and secrets locally.";

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Standard => "standard",
            Self::Full => "full",
        }
    }

    pub fn parse(value: &str) -> io::Result<Self> {
        match value {
            "off" => Ok(Self::Off),
            "standard" => Ok(Self::Standard),
            "full" => Ok(Self::Full),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected off, standard or full",
            )),
        }
    }
}

fn path() -> io::Result<PathBuf> {
    std::env::home_dir()
        .filter(|p| p.is_absolute())
        .map(|p| p.join(".config/agentor/diagnostics-mode"))
        .ok_or_else(|| io::Error::other("no absolute home directory"))
}

pub fn saved() -> io::Result<Option<Mode>> {
    read(&path()?)
}

fn read(path: &Path) -> io::Result<Option<Mode>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Ok(meta) if meta.is_file() && meta.len() <= 16 => (),
        Err(e) => return Err(e),
        _ => return Err(io::Error::other("invalid diagnostics preference file")),
    }
    Mode::parse(fs::read_to_string(path)?.trim()).map(Some)
}

pub fn save(mode: Mode) -> io::Result<()> {
    write(&path()?, mode)
}

fn write(path: &Path, mode: Mode) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("missing settings directory"))?;
    fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    writeln!(file, "{}", mode.name())?;
    file.persist(path)?;
    Ok(())
}

/// None requests an interactive choice. A one-run override never touches the profile.
pub fn resolve(flag: Option<Mode>, interactive: bool) -> io::Result<Option<Mode>> {
    if flag.is_some() {
        return Ok(flag);
    }
    Ok(saved()?.or_else(|| (!interactive).then_some(Mode::Standard)))
}

#[test]
fn unset_is_distinct_from_standard_and_invalid_is_not_consent() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("settings/mode");
    assert_eq!(read(&path)?, None);
    for mode in [Mode::Standard, Mode::Full, Mode::Off] {
        write(&path, mode)?;
        assert_eq!(read(&path)?, Some(mode));
    }
    fs::write(&path, "full extra")?;
    assert!(read(&path).is_err());
    Ok(())
}
