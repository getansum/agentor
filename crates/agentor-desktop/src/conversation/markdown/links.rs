//! Adapt Markdown destinations to the URLs GPUI's native link handler expects.
use percent_encoding::percent_decode_str;
use pulldown_cmark::{Event, LinkType, Options, Parser, Tag, TagEnd};
use std::{borrow::Cow, path::Path};
use url::Url;

pub(super) fn options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH
}

/// Expand reference links before the transcript is split into independently
/// parsed blocks. Keep inline labels as Markdown, including code and images.
pub(super) fn normalize<'a>(source: &'a str, root: Option<&Path>) -> Cow<'a, str> {
    let mut output = String::new();
    let mut copied = 0;
    let mut link = None;
    let mut image_depth = 0;
    for (event, span) in Parser::new_ext(source, options()).into_offset_iter() {
        if matches!(event, Event::Start(Tag::Image { .. })) {
            image_depth += 1;
        } else if matches!(event, Event::End(TagEnd::Image)) {
            image_depth -= 1;
        }
        // Links in image alt text are not interactive. The matching image end
        // still contributes its full span to the label of an enclosing link.
        if image_depth != 0 {
            continue;
        }
        match event {
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                ..
            }) if !matches!(link_type, LinkType::Autolink | LinkType::Email) => {
                let reference = link_type != LinkType::Inline;
                if let Some(url) =
                    local_url(&dest_url, root).or_else(|| reference.then(|| dest_url.to_string()))
                {
                    link = Some((url, title, span.start + 1, span));
                }
            }
            Event::End(TagEnd::Link) => {
                if let Some((url, title, label_end, range)) = link.take() {
                    // The closing bracket follows the last inline event (which
                    // may itself contain brackets, e.g. an image or code span).
                    let Some(close) = source[label_end..range.end].find(']') else {
                        continue;
                    };
                    output.push_str(&source[copied..label_end + close + 1]);
                    output.push_str("(<");
                    // Angle destinations preserve spaces and parentheses.
                    output.push_str(
                        &url.replace('\\', "%5C")
                            .replace('<', "%3C")
                            .replace('>', "%3E")
                            .replace('&', "&amp;"),
                    );
                    output.push('>');
                    if !title.is_empty() {
                        output.push_str(" \"");
                        output.push_str(
                            &title
                                .replace('&', "&amp;")
                                .replace('\\', "\\\\")
                                .replace('"', "\\\""),
                        );
                        output.push('"');
                    }
                    output.push(')');
                    copied = range.end;
                }
            }
            _ => {
                if let Some((_, _, end, range)) = &mut link {
                    *end = (*end).max(span.end.min(range.end));
                }
            }
        }
    }
    if copied == 0 {
        return Cow::Borrowed(source);
    }
    output.push_str(&source[copied..]);
    Cow::Owned(output)
}

fn local_url(destination: &str, root: Option<&Path>) -> Option<String> {
    // A source line suffix is useful in text reports, but the OS needs the
    // path without it. Preserve a literal '#' when escaped as %23.
    let path = destination
        .split_once('#')
        .map_or(destination, |(path, _)| path);
    if path.is_empty() || path.starts_with("//") {
        return None;
    }
    if let Some(path) = path.strip_prefix("sandbox:") {
        // A provider URI is only usable when it names a real local path;
        // there is no remote sandbox mounted by the Desktop client.
        return file_url(path, None);
    }
    if Path::new(path).is_absolute() || Url::parse(path).is_err() {
        return file_url(path, root);
    }
    None // explicit URL schemes already go to GPUI unchanged
}

fn file_url(path: &str, root: Option<&Path>) -> Option<String> {
    let decoded = percent_decode_str(path).decode_utf8().ok()?;
    let path = Path::new(decoded.as_ref());
    if path.as_os_str().is_empty() || decoded.contains('\0') {
        return None;
    }
    let absolute = if path.is_absolute() {
        path.to_owned()
    } else {
        root?.join(path)
    };
    Url::from_file_path(absolute).ok().map(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_local_links_and_resolves_references_without_touching_code_or_web_urls() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let source = concat!(
            "[**Кадр** `x[y]`](<shots/first frame.png> \"title\") · [Second][view]\n\n",
            "[view]: shots/a%23b&amp;copy;.png#L3\n\n",
            "[Web](https://example.com/a?q=b#c) ` [code](foo.png) `\n\n",
            "```md\n[code](foo.png)\n```",
        );
        let normalized = normalize(source, Some(&root));
        let expected = ["shots/first frame.png", "shots/a#b&copy;.png"]
            .map(|path| Url::from_file_path(root.join(path)).unwrap().to_string());
        let destinations = Parser::new_ext(&normalized, options())
            .filter_map(|event| match event {
                Event::Start(Tag::Link { dest_url, .. }) => Some(dest_url.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            destinations,
            [
                expected[0].as_str(),
                &expected[1],
                "https://example.com/a?q=b#c"
            ]
        );
        assert!(normalized.contains("[**Кадр** `x[y]`]"));
        assert!(normalized.contains(" \"title\")"));
        assert!(normalized.contains("` [code](foo.png) `"));
        assert!(normalized.contains("```md\n[code](foo.png)\n```"));
    }

    #[test]
    fn absolute_links_work_without_a_project_but_relative_links_do_not_use_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("frame.png");
        let expected = Url::from_file_path(&path).unwrap().to_string();
        assert_eq!(
            local_url(path.to_str().unwrap(), None),
            Some(expected.clone())
        );
        assert_eq!(local_url("frame.png", None), None);
        assert_eq!(local_url(&expected, None), None);
        assert_eq!(local_url("#section", Some(dir.path())), None);
        assert_eq!(local_url("//example.com/share", Some(dir.path())), None);
    }
}
