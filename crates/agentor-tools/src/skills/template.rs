use std::io;

/// Claude-compatible argument placeholders, with single-pass expansion so that
/// inserted text cannot become a second placeholder. All other syntax stays literal.
pub(super) fn expand(text: &str, arguments: &str) -> io::Result<String> {
    let bounded = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expanded skill exceeds its text budget",
        )
    };
    if arguments.len() > super::TEXT_BYTES || arguments.contains('\0') {
        return Err(bounded());
    }
    let split = shlex::split(arguments);
    let mut tail = text;
    let mut output = String::new();
    let mut uses_arguments = false;
    while let Some(index) = tail.find('$') {
        output.push_str(&tail[..index]);
        tail = &tail[index + 1..];
        if let Some(rest) = tail.strip_prefix("ARGUMENTS[") {
            if let Some(end) = rest.find(']')
                && let Some(argument) = indexed(&rest[..end], split.as_deref())
            {
                output.push_str(argument);
                tail = &rest[end + 1..];
                uses_arguments = true;
            } else {
                output.push('$');
            }
        } else if let Some(rest) = tail.strip_prefix("ARGUMENTS").filter(|rest| boundary(rest)) {
            output.push_str(arguments);
            tail = rest;
            uses_arguments = true;
        } else {
            let end = tail.bytes().take_while(u8::is_ascii_digit).count();
            if end > 0
                && boundary(&tail[end..])
                && let Some(argument) = indexed(&tail[..end], split.as_deref())
            {
                output.push_str(argument);
                tail = &tail[end..];
                uses_arguments = true;
            } else {
                output.push('$');
            }
        }
        if output.len() > super::TEXT_BYTES {
            return Err(bounded());
        }
    }
    output.push_str(tail);
    if !uses_arguments && !arguments.trim().is_empty() {
        output.push_str("\n\nARGUMENTS: ");
        output.push_str(arguments);
    }
    if output.len() > super::TEXT_BYTES || output.lines().count() > super::TEXT_LINES {
        return Err(bounded());
    }
    Ok(output)
}

fn indexed<'a>(index: &str, split: Option<&'a [String]>) -> Option<&'a str> {
    let index = index.parse::<usize>().ok()?;
    Some(split?.get(index).map_or("", String::as_str))
}

fn boundary(rest: &str) -> bool {
    rest.as_bytes()
        .first()
        .is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_')
}
