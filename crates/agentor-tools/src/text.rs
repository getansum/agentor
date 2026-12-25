use std::io::{self, BufRead};
use std::path::Path;

use crate::workspace::Workspace;

/// Лимиты выдачи. Байты учитывают текст и пути без служебных полей.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutputLimits {
    pub max_items: usize,
    pub max_bytes: usize,
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self {
            max_items: 200,
            max_bytes: 64 * 1024,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReadOptions {
    /// Первая строка (нумерация с 1). `None` означает начало файла.
    pub start_line: Option<usize>,
    /// Последняя строка включительно. `None` означает конец файла.
    pub end_line: Option<usize>,
    pub limits: OutputLimits,
    /// Заполнить [`ReadResult::total_lines`], дочитав файл после страницы.
    pub count_lines: bool,
}

/// Файлы длиннее не дочитываются только ради числа строк.
const COUNTED_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextLine {
    pub number: usize,
    pub text: String,
    /// Байтовое смещение начала фрагмента в исходной строке.
    pub byte_offset: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadResult {
    pub lines: Vec<TextLine>,
    /// Номер следующей строки файла, если она существует.
    pub next_line: Option<usize>,
    /// Число строк файла, если его запросили и файл не слишком велик.
    pub total_lines: Option<usize>,
}

impl Workspace {
    /// Читает диапазон строк обычного UTF-8 файла. CRLF и LF не входят в текст строки.
    pub fn read(&self, path: impl AsRef<Path>, options: ReadOptions) -> io::Result<ReadResult> {
        self.read_from(path.as_ref(), options, 0)
    }

    pub(crate) fn read_from(
        &self,
        path: &Path,
        options: ReadOptions,
        offset: usize,
    ) -> io::Result<ReadResult> {
        let start = options.start_line.unwrap_or(1);
        let end = options.end_line.unwrap_or(usize::MAX);
        if start == 0 || end < start {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid line range",
            ));
        }

        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid start_byte within start_line",
            )
        };
        let mut reader = self.open_file(path)?;
        let mut lines = Vec::new();
        for skipped in 1..start {
            if reader.skip_until(b'\n')? == 0 {
                if offset != 0 {
                    return Err(invalid());
                }
                return Ok(ReadResult {
                    lines,
                    next_line: None,
                    total_lines: options.count_lines.then_some(skipped - 1),
                });
            }
        }
        let count_lines =
            options.count_lines && reader.get_ref().metadata()?.len() <= COUNTED_BYTES;

        if offset != 0 {
            let mut left = offset;
            let mut scan = Utf8Scan::default();
            while left > 0 {
                let chunk = reader.fill_buf()?;
                let n = left.min(chunk.len());
                let prefix = &chunk[..n];
                if n == 0 || prefix.contains(&b'\n') || prefix.contains(&0) {
                    return Err(invalid());
                }
                scan.push(prefix).map_err(|_| invalid())?;
                reader.consume(n);
                left -= n;
            }
            if scan.incomplete().is_some() || reader.fill_buf()?.is_empty() {
                return Err(invalid());
            }
        }
        let mut number = start;
        let mut remaining_bytes = options.limits.max_bytes;
        while number <= end && lines.len() < options.limits.max_items {
            let Some(mut line) = read_bounded_line(&mut reader, number, remaining_bytes)? else {
                break;
            };
            if remaining_bytes == 0 && line.truncated {
                return Ok(ReadResult {
                    lines,
                    next_line: Some(number),
                    total_lines: total_lines(&mut reader, number, count_lines)?,
                });
            }
            if number == start {
                line.byte_offset = offset;
            }
            remaining_bytes -= line.text.len();
            let truncated = line.truncated;
            lines.push(line);
            number += 1;
            if truncated {
                break;
            }
        }
        let next_line = (!reader.fill_buf()?.is_empty()).then_some(number);
        let total_lines = total_lines(&mut reader, number - 1, count_lines)?;
        Ok(ReadResult {
            lines,
            next_line,
            total_lines,
        })
    }
}

/// Прибавляет к прочитанным строкам оставшиеся.
fn total_lines(
    reader: &mut impl BufRead,
    consumed: usize,
    count: bool,
) -> io::Result<Option<usize>> {
    count
        .then(|| Ok(consumed + remaining_lines(reader)?))
        .transpose()
}

/// Считает строки до конца потока, включая последнюю без перевода строки.
pub(crate) fn remaining_lines(reader: &mut impl BufRead) -> io::Result<usize> {
    let mut lines = 0;
    let mut open = false;
    loop {
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let Some(&last) = chunk.last() else {
            return Ok(lines + usize::from(open));
        };
        lines += memchr::memchr_iter(b'\n', chunk).count();
        open = last != b'\n';
        let len = chunk.len();
        reader.consume(len);
    }
}

pub(crate) fn text_line(bytes: &[u8]) -> io::Result<&str> {
    if bytes.contains(&0) {
        return Err(nul_byte_error());
    }
    str::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn nul_byte_error() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "binary file (NUL byte)")
}

/// Потребляет физическую строку целиком, сохраняя только префикс в пределах `max_bytes`.
fn read_bounded_line(
    reader: &mut impl BufRead,
    number: usize,
    max_bytes: usize,
) -> io::Result<Option<TextLine>> {
    let mut line = BoundedLine::default();
    let mut pending_cr = false;
    let mut started = false;
    loop {
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if chunk.is_empty() {
            if !started {
                return Ok(None);
            }
            if pending_cr {
                line.push(b"\r", max_bytes);
            }
            break;
        }
        started = true;

        let lf = chunk.iter().position(|&byte| byte == b'\n');
        if pending_cr && lf != Some(0) {
            line.push(b"\r", max_bytes);
        }
        let bytes = &chunk[..lf.unwrap_or(chunk.len())];
        // CR на границе буфера может быть частью CRLF или содержимым строки.
        let body = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        pending_cr = body.len() != bytes.len();
        let consumed = bytes.len() + usize::from(lf.is_some());
        line.push(body, max_bytes);
        reader.consume(consumed);
        if lf.is_some() {
            break;
        }
    }
    line.finish(number).map(Some)
}

#[derive(Default)]
struct BoundedLine {
    prefix: Vec<u8>,
    has_nul: bool,
    utf8: Utf8Scan,
    utf8_error: Option<LineUtf8Error>,
}

impl BoundedLine {
    fn push(&mut self, bytes: &[u8], max_bytes: usize) {
        self.has_nul |= bytes.contains(&0);
        if !self.has_nul && self.utf8_error.is_none() {
            self.utf8_error = self.utf8.push(bytes).err();
            let count = bytes.len().min(max_bytes - self.prefix.len());
            self.prefix.extend_from_slice(&bytes[..count]);
        }
    }

    fn finish(self, number: usize) -> io::Result<TextLine> {
        if self.has_nul {
            return Err(nul_byte_error());
        }
        if let Some(error) = self.utf8_error.or_else(|| self.utf8.incomplete()) {
            return Err(error.into_io_error());
        }
        let truncated = self.prefix.len() < self.utf8.valid_up_to;
        let text = String::from_utf8(self.prefix)
            .or_else(|error| {
                // Физическая строка валидна: только лимит мог разрезать последний символ.
                let end = error.utf8_error().valid_up_to();
                let mut bytes = error.into_bytes();
                bytes.truncate(end);
                String::from_utf8(bytes)
            })
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.utf8_error()))?;
        Ok(TextLine {
            number,
            text,
            byte_offset: 0,
            truncated,
        })
    }
}

/// Проверяет целые срезы через std, перенося между ними только незаконченный символ.
#[derive(Default)]
struct Utf8Scan {
    valid_up_to: usize,
    pending: [u8; 4],
    pending_len: usize,
}

impl Utf8Scan {
    fn push(&mut self, mut bytes: &[u8]) -> Result<(), LineUtf8Error> {
        while self.pending_len != 0 && !bytes.is_empty() {
            self.pending[self.pending_len] = bytes[0];
            self.pending_len += 1;
            bytes = &bytes[1..];
            match str::from_utf8(&self.pending[..self.pending_len]) {
                Ok(_) => {
                    self.valid_up_to += self.pending_len;
                    self.pending_len = 0;
                }
                Err(error) if error.error_len().is_some() => {
                    return Err(LineUtf8Error::new(self.valid_up_to, error));
                }
                Err(_) => {}
            }
        }
        match str::from_utf8(bytes) {
            Ok(_) => self.valid_up_to += bytes.len(),
            Err(error) if error.error_len().is_some() => {
                return Err(LineUtf8Error::new(self.valid_up_to, error));
            }
            Err(error) => {
                self.valid_up_to += error.valid_up_to();
                let tail = &bytes[error.valid_up_to()..];
                self.pending_len = tail.len();
                self.pending[..tail.len()].copy_from_slice(tail);
            }
        }
        Ok(())
    }

    fn incomplete(&self) -> Option<LineUtf8Error> {
        str::from_utf8(&self.pending[..self.pending_len])
            .err()
            .map(|error| LineUtf8Error::new(self.valid_up_to, error))
    }
}

// Utf8Error сообщает смещение в срезе; для диагностики нужно смещение во всей строке.
#[derive(Debug)]
struct LineUtf8Error {
    base: usize,
    error: std::str::Utf8Error,
}

impl LineUtf8Error {
    fn new(base: usize, error: std::str::Utf8Error) -> Self {
        Self { base, error }
    }

    fn into_io_error(self) -> io::Error {
        if self.base == 0 {
            io::Error::new(io::ErrorKind::InvalidData, self.error)
        } else {
            io::Error::new(io::ErrorKind::InvalidData, self)
        }
    }
}

impl std::fmt::Display for LineUtf8Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let offset = self.base + self.error.valid_up_to();
        match self.error.error_len() {
            Some(length) => write!(
                formatter,
                "invalid utf-8 sequence of {length} bytes from index {offset}"
            ),
            None => write!(
                formatter,
                "incomplete utf-8 byte sequence from index {offset}"
            ),
        }
    }
}

impl std::error::Error for LineUtf8Error {}

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use super::*;

    #[test]
    fn bounded_reader_handles_utf8_and_crlf_at_every_buffer_boundary() {
        let bytes = "a€🦀\r\r\n\r\nlast\r".as_bytes();
        for capacity in 1..=bytes.len() {
            let mut reader = BufReader::with_capacity(capacity, bytes);
            for (number, limit, text, truncated) in [
                (1, 6, "a€", true),
                (2, 0, "", false),
                (3, 5, "last\r", false),
            ] {
                assert_eq!(
                    read_bounded_line(&mut reader, number, limit).unwrap(),
                    Some(TextLine {
                        number,
                        text: text.into(),
                        byte_offset: 0,
                        truncated,
                    }),
                    "buffer capacity {capacity}",
                );
            }
            assert!(read_bounded_line(&mut reader, 4, 1).unwrap().is_none());
        }
    }

    #[test]
    fn remaining_lines_include_an_unterminated_last_line() {
        for (text, expected) in [("", 0), ("a", 1), ("a\n", 1), ("a\n\n", 2), ("a\nb", 2)] {
            for capacity in 1..=3 {
                let mut reader = BufReader::with_capacity(capacity, text.as_bytes());
                assert_eq!(remaining_lines(&mut reader).unwrap(), expected, "{text:?}");
            }
        }
    }

    #[test]
    fn bounded_reader_reports_the_same_utf8_diagnostic_as_the_whole_line() {
        for body in [b"abc\xf0\x9f!".as_slice(), b"abc\xf0\x9f", b"abc\xf0\x9f\r"] {
            let expected = str::from_utf8(body).unwrap_err().to_string();
            let mut bytes = body.to_vec();
            bytes.extend_from_slice(b"\r\nnext");
            for capacity in 1..=bytes.len() {
                let mut reader = BufReader::with_capacity(capacity, bytes.as_slice());
                let error = read_bounded_line(&mut reader, 1, 1).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert_eq!(error.to_string(), expected, "buffer capacity {capacity}");
                assert_eq!(
                    read_bounded_line(&mut reader, 2, 4).unwrap().unwrap().text,
                    "next"
                );
            }
        }
    }
}
