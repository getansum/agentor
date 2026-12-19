//! Пользовательское состояние Desktop. Черновики остаются только в памяти окна.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{env, fs, io};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::theme::{ACTIVITY, SIDE};

const MAX_RECENT: usize = 12;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub tabs: Vec<i64>,
    pub sidebar: bool,
    pub notifications: bool,
    pub activity: Option<bool>,
    pub left: f32,
    pub right: f32,
}

pub const MIN_CHAT: f32 = 360.;

impl Layout {
    /// Reserve the editor before allocating side panels; never persist a window-size clamp.
    pub fn fit(&self, available: f32, activity: bool) -> (f32, f32) {
        let budget = available - MIN_CHAT;
        let min_right = if activity { 210. } else { 0. };
        let left = if self.sidebar {
            self.left
                .clamp(160., 440.)
                .min((budget - min_right).max(160.))
        } else {
            0.
        };
        let right = if activity {
            self.right.clamp(210., 600.).min((budget - left).max(210.))
        } else {
            0.
        };
        (left, right)
    }
}

#[test]
fn narrow_panels_leave_room_for_chat() {
    let mut layout = Layout::default();
    assert_eq!(layout.fit(1392., true), (SIDE, ACTIVITY));
    assert_eq!(layout.fit(732., true), (162., 210.));
    assert_eq!(layout.fit(732., false), (SIDE, 0.));
    layout.sidebar = false;
    assert_eq!(layout.fit(732., true), (0., 372.));
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            tabs: Vec::new(),
            sidebar: true,
            notifications: true,
            activity: None,
            left: SIDE,
            right: ACTIVITY,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    recent: Vec<PathBuf>,
    layouts: BTreeMap<PathBuf, Layout>,
}

pub(crate) fn directory() -> io::Result<PathBuf> {
    env::home_dir()
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".config/agentor"))
        .ok_or_else(|| io::Error::other("Не найден домашний каталог"))
}

impl Settings {
    fn read(dir: &Path) -> io::Result<Self> {
        let bytes = match fs::read(dir.join("desktop.json")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let mut settings: Self = serde_json::from_slice(&bytes).unwrap_or_default();
        settings.recent.truncate(MAX_RECENT);
        Ok(settings)
    }

    fn save(dir: &Path, project: &Path, layout: &Layout) -> io::Result<()> {
        let mut settings = Self::read(dir)?;
        settings.recent.retain(|path| path != project);
        settings.recent.insert(0, project.to_owned());
        settings.recent.truncate(MAX_RECENT);
        settings.layouts.insert(project.to_owned(), layout.clone());

        fs::create_dir_all(dir)?;
        let mut file = NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, &settings)?;
        file.persist(dir.join("desktop.json"))?;
        Ok(())
    }
}

/// Previous releases tracked folders only as a side effect of saving layouts.
pub(crate) fn legacy_folders(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let settings = Settings::read(dir)?;
    let mut folders = settings.recent;
    for path in settings.layouts.into_keys() {
        if !folders.contains(&path) {
            folders.push(path);
        }
    }
    Ok(folders)
}

fn settings() -> Settings {
    directory()
        .and_then(|dir| Settings::read(&dir))
        .unwrap_or_default()
}

/// Отсутствующий или нечитаемый файл не мешает открытию проекта.
pub fn load(project: &Path) -> Layout {
    settings().layouts.remove(project).unwrap_or_default()
}

/// Обновляет список недавних проектов, сохраняя раскладки и за пределами списка.
pub fn save(project: &Path, layout: &Layout) -> io::Result<()> {
    Settings::save(&directory()?, project, layout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_survive_recent_limit_and_reopening() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("config");
        let first = temp.path().join("проект");
        let layout = Layout {
            tabs: vec![9, 8],
            sidebar: false,
            notifications: false,
            activity: Some(true),
            left: 256.,
            right: 420.,
        };
        Settings::save(&dir, &first, &layout)?;
        for index in 0..MAX_RECENT {
            let project = temp.path().join(index.to_string());
            Settings::save(&dir, &project, &Layout::default())?;
        }
        let saved = Settings::read(&dir)?;
        assert_eq!(saved.recent.len(), MAX_RECENT);
        assert!(!saved.recent.contains(&first));
        assert_eq!(saved.layouts.get(&first), Some(&layout));

        let reopened = temp.path().join("1");
        Settings::save(&dir, &reopened, &layout)?;
        let saved = Settings::read(&dir)?;
        assert_eq!(saved.recent.first(), Some(&reopened));
        assert!(!saved.recent[1..].contains(&reopened));
        assert_eq!(saved.layouts.get(&reopened), Some(&layout));
        Ok(())
    }

    #[test]
    fn missing_and_corrupt_files_do_not_prevent_saving() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        assert!(Settings::read(dir)?.recent.is_empty());
        fs::write(dir.join("desktop.json"), b"{")?;
        assert!(Settings::read(dir)?.layouts.is_empty());
        Settings::save(dir, dir, &Layout::default())?;
        assert_eq!(
            Settings::read(dir)?.layouts.get(dir),
            Some(&Layout::default())
        );
        Ok(())
    }
}
