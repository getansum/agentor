//! Desktop-owned folder registry. Conversation data stays in the project catalogues.
use agentor_desktop_model::{contracts::Entry, sessions::Group};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug, PartialEq, Eq)]
pub struct Focus {
    pub directory: PathBuf,
    pub number: i64,
    pub session_id: String,
}

pub struct Registry(Connection);

impl Registry {
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let db = Connection::open(dir.join("desktop.sqlite3"))?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS folders (
            id INTEGER PRIMARY KEY, path BLOB NOT NULL UNIQUE
        );
        CREATE TABLE IF NOT EXISTS desktop_focus (
            slot INTEGER PRIMARY KEY CHECK (slot = 1),
            path BLOB NOT NULL, number INTEGER NOT NULL, session_id TEXT NOT NULL
        );
        CREATE TRIGGER IF NOT EXISTS clear_desktop_focus AFTER DELETE ON folders
        BEGIN DELETE FROM desktop_focus WHERE path = OLD.path; END;",
        )?;
        Ok(Self(db))
    }

    pub fn restore(&mut self, dir: &Path) -> Result<Vec<PathBuf>> {
        let transaction = self
            .0
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version =
            transaction.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?;
        if version == 0 {
            for path in crate::layout::legacy_folders(dir)? {
                if path.is_absolute() {
                    let path = canonical_project(&path).unwrap_or(path);
                    insert(&transaction, &path)?;
                }
            }
            transaction.pragma_update(None, "user_version", 1)?;
        }
        let folders = transaction
            .prepare("SELECT path FROM folders ORDER BY id")?
            .query_map([], |row| row.get::<_, Vec<u8>>(0))?
            .map(|bytes| bytes.map(decode))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        transaction.commit()?;
        Ok(folders)
    }

    pub fn focus(&self) -> Result<Option<Focus>> {
        Ok(self
            .0
            .query_row(
                "SELECT path, number, session_id FROM desktop_focus WHERE slot = 1",
                [],
                |row| {
                    Ok(Focus {
                        directory: decode(row.get(0)?),
                        number: row.get(1)?,
                        session_id: row.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn remember_focus(dir: &Path, focus: &Focus) -> Result<()> {
        // Very small UI-thread write: do not wait behind a registry writer.
        // Opening with no CREATE keeps the registry as the owner of this row.
        let db = Connection::open_with_flags(
            dir.join("desktop.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        db.busy_timeout(Duration::ZERO)?;
        db.execute(
            "INSERT INTO desktop_focus (slot, path, number, session_id)
             SELECT 1, path, ?2, ?3 FROM folders WHERE path = ?1
             ON CONFLICT(slot) DO UPDATE SET path = excluded.path, number = excluded.number,
                 session_id = excluded.session_id",
            params![encode(&focus.directory), focus.number, focus.session_id],
        )?;
        Ok(())
    }

    pub fn register(&self, path: &Path) -> Result<()> {
        insert(&self.0, path)?;
        Ok(())
    }

    /// Remove the exact registered path, even if the folder is no longer accessible.
    pub fn unregister(&self, path: &Path) -> Result<()> {
        self.0
            .execute("DELETE FROM folders WHERE path = ?1", params![encode(path)])?;
        Ok(())
    }
}

fn insert(db: &Connection, path: &Path) -> rusqlite::Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO folders (path) VALUES (?1)",
        params![encode(path)],
    )?;
    Ok(())
}

pub fn canonical_project(path: &Path) -> std::result::Result<PathBuf, String> {
    agentor_runtime::project_data::workspace(path, false)
        .map(|root| root.as_path().to_owned())
        .map_err(|error| error.to_string())
}

pub fn group(directory: PathBuf) -> Group {
    let mut label = directory
        .file_name()
        .unwrap_or(directory.as_os_str())
        .to_string_lossy()
        .into_owned();
    let entries = match agentor_runtime::project_data::sessions(&directory) {
        Ok((root, entries)) if root.as_path() == directory => entries
            .into_iter()
            .map(|entry| Entry {
                number: entry.number,
                title: entry.title,
                busy: false,
                waiting: false,
            })
            .collect(),
        _ => {
            label.push_str(" · unavailable");
            Vec::new()
        }
    };
    Group {
        directory,
        label,
        entries,
    }
}

#[cfg(unix)]
fn encode(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}
#[cfg(unix)]
fn decode(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(bytes).into()
}
#[cfg(windows)]
fn encode(path: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect()
}
#[cfg(windows)]
fn decode(bytes: Vec<u8>) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    let wide = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes)
        .collect::<Vec<_>>();
    std::ffi::OsString::from_wide(&wide).into()
}

#[test]
fn foreground_focus_survives_reopen_and_forgets_removed_folders() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let workspace = dir.join("workspace");
    let db = Registry::open(dir).unwrap();
    let focus = Focus {
        directory: workspace.clone(),
        number: 12,
        session_id: "saved-session".into(),
    };
    Registry::remember_focus(dir, &focus).unwrap();
    assert!(db.focus().unwrap().is_none());
    db.register(&workspace).unwrap();
    Registry::remember_focus(dir, &focus).unwrap();
    drop(db);
    let db = Registry::open(dir).unwrap();
    assert_eq!(db.focus().unwrap(), Some(focus));
    db.unregister(&workspace).unwrap();
    db.register(&workspace).unwrap();
    assert!(db.focus().unwrap().is_none());
}
