use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
use toml_edit::{DocumentMut, Item, Table, value};

use super::{McpConfig, read_source};

#[derive(Clone, Copy, Debug)]
pub enum Layer {
    Global,
    Project,
    Local,
}

impl Layer {
    /// `base` is the user home for Global, the workspace root otherwise.
    pub fn path(self, base: &Path) -> PathBuf {
        base.join(match self {
            Self::Global => ".config/agentor/mcp.toml",
            Self::Project => ".agentor/mcp.toml",
            Self::Local => ".agentor/local/mcp.toml",
        })
    }
}

/// Add a new remote server without replacing an existing declaration in this layer.
pub fn add_remote(path: &Path, server: &str, url: &str, oauth: bool) -> io::Result<()> {
    edit(path, |servers| {
        if servers.contains_key(server) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "MCP server already exists in this layer",
            ));
        }
        let mut table = Table::new();
        table["transport"] = value("streamable-http");
        table["url"] = value(url);
        if oauth {
            table["oauth"] = value(true);
        }
        servers.insert(server, Item::Table(table));
        Ok(())
    })
}

/// Only remove this layer's declaration. A lower priority server may become visible again.
pub fn remove(path: &Path, server: &str) -> io::Result<()> {
    edit(path, |servers| {
        servers.remove(server).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "MCP server not found in this layer",
            )
        })?;
        Ok(())
    })
}

fn edit(path: &Path, modify: impl FnOnce(&mut Table) -> io::Result<()>) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing MCP config directory"))?;
    fs::create_dir_all(parent)?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("toml.lock"))?;
    lock.try_lock().map_err(io::Error::other)?;
    if path.is_symlink() {
        return Err(io::Error::other("refusing to replace a symlinked MCP file"));
    }
    let input = match read_source(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => "[servers]\n".into(),
        Err(e) => return Err(e),
    };
    McpConfig::from_toml(&input).map_err(io::Error::other)?;
    let mut doc = input
        .parse::<DocumentMut>()
        .map_err(|_| io::Error::other("invalid MCP file"))?;
    let servers = doc
        .get_mut("servers")
        .and_then(Item::as_table_mut)
        .ok_or_else(|| io::Error::other("expected an editable [servers] table"))?;
    modify(servers)?;
    servers.set_implicit(false);
    let output = doc.to_string();
    if output.len() > crate::local_toml::MAX_BYTES {
        return Err(io::Error::other("MCP file exceeds 1 MiB"));
    }
    McpConfig::from_toml(&output).map_err(io::Error::other)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(output.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}
