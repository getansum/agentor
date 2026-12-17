use std::{
    fs,
    io::{self, Read},
    path::Path,
};

pub const MAX_BYTES: usize = 1024 * 1024;

/// Reads an explicit regular file with a byte limit. The path and handle checks
/// do not prevent a concurrent replacement from affecting the open operation.
pub fn read_source(path: &Path) -> io::Result<String> {
    require_regular_file(&fs::metadata(path)?)?;
    let file = fs::File::open(path)?;
    require_regular_file(&file.metadata()?)?;

    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file exceeds the 1 MiB limit",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "file is not valid UTF-8"))
}

fn require_regular_file(metadata: &fs::Metadata) -> io::Result<()> {
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "input must be a regular file",
        ));
    }
    Ok(())
}

pub fn line_and_column(source: &str, offset: usize) -> (usize, usize) {
    source[..source.floor_char_boundary(offset)]
        .chars()
        .fold((1, 1), |(line, column), ch| match ch {
            '\n' => (line + 1, 1),
            _ => (line, column + 1),
        })
}

pub fn format_location(location: Option<(usize, usize)>) -> String {
    location.map_or_else(String::new, |(line, column)| {
        format!(" at line {line}, column {column}")
    })
}
