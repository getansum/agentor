//! Пользовательское состояние Desktop. Черновики остаются только в памяти окна.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{env, fs, io};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::theme::{ACTIVITY, SIDE};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub sidebar: bool,
    pub activity: Option<bool>,
    pub left: f32,
    pub right: f32,
}

pub const MIN_CHAT: f32 = 360.;

#[derive(Clone, Copy)]
pub(crate) enum Side {
    Projects,
    Activity,
}

impl Side {
    fn range(self) -> (f32, f32) {
        match self {
            Self::Projects => (160., 440.),
            Self::Activity => (210., 600.),
        }
    }
}

impl Layout {
    /// Reserve the editor before allocating side panels; never persist a window-size clamp.
    pub fn fit(&self, available: f32, activity: bool) -> (f32, f32) {
        let min_right = if activity {
            Side::Activity.range().0
        } else {
            0.
        };
        let left = if self.sidebar {
            Self::fit_side(Side::Projects, self.left, available, min_right)
        } else {
            0.
        };
        let right = if activity {
            Self::fit_side(Side::Activity, self.right, available, left)
        } else {
            0.
        };
        (left, right)
    }

    pub(crate) fn fit_side(side: Side, width: f32, available: f32, opposite: f32) -> f32 {
        let (min, max) = side.range();
        width.clamp(min, max.min((available - MIN_CHAT - opposite).max(min)))
    }

    pub(crate) fn resize(&mut self, side: Side, width: f32) {
        let (min, max) = side.range();
        *match side {
            Side::Projects => &mut self.left,
            Side::Activity => &mut self.right,
        } = width.clamp(min, max);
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
            sidebar: true,
            activity: None,
            left: SIDE,
            right: ACTIVITY,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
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
        Ok(serde_json::from_slice(&bytes).unwrap_or_default())
    }

    fn save(dir: &Path, project: &Path, layout: &Layout) -> io::Result<()> {
        let mut settings = Self::read(dir)?;
        settings.layouts.insert(project.to_owned(), layout.clone());

        fs::create_dir_all(dir)?;
        let mut file = NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut file, &settings)?;
        file.persist(dir.join("desktop.json"))?;
        Ok(())
    }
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

/// Сохраняет раскладку проекта, не меняя раскладки остальных.
pub fn save(project: &Path, layout: &Layout) -> io::Result<()> {
    Settings::save(&directory()?, project, layout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_project_keeps_its_own_layout() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().join("config");
        let first = temp.path().join("проект");
        let second = temp.path().join("second");
        let layout = Layout {
            sidebar: false,
            activity: Some(true),
            left: 256.,
            right: 420.,
        };
        Settings::save(&dir, &first, &layout)?;
        Settings::save(&dir, &second, &Layout::default())?;
        let saved = Settings::read(&dir)?;
        assert_eq!(saved.layouts.get(&first), Some(&layout));
        assert_eq!(saved.layouts.get(&second), Some(&Layout::default()));
        Ok(())
    }

    #[test]
    fn missing_and_corrupt_files_do_not_prevent_saving() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        assert!(Settings::read(dir)?.layouts.is_empty());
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
