//! Compatibility settings shared by the typed configuration and legacy credential files.
pub(crate) mod nodes;

use serde::de::DeserializeOwned;
use serde_saphyr::granit_parser::{Event, Parser, ScalarStyle};
use std::borrow::Cow;

pub(crate) fn options() -> serde_saphyr::Options {
    serde_saphyr::options! {
        strict_booleans: true,
        merge_keys: serde_saphyr::MergeKeyPolicy::AsOrdinary,
        with_snippet: false,
        ignore_binary_tag_for_string: true,
    }
}

/// Saphyr treats every case permutation of null, and every explicitly
/// null-tagged scalar, as None. Preserve the spelling and style of legacy
/// strings before asking Serde to decode optional fields. Use parser spans so
/// text inside quoted strings, block scalars and comments is never edited.
pub(crate) fn legacy_text(bytes: &[u8]) -> Result<Cow<'_, str>, ()> {
    let input = std::str::from_utf8(bytes).map_err(|_| ())?;
    if !input.contains('!')
        && !bytes
            .windows(4)
            .any(|w| w.eq_ignore_ascii_case(b"null") && !matches!(w, b"null" | b"Null" | b"NULL"))
    {
        return Ok(Cow::Borrowed(input));
    }
    let mut output = String::new();
    let mut copied = 0;
    for event in Parser::new_from_str(input) {
        let (event, span) = event.map_err(|_| ())?;
        let Event::Scalar(value, style, _, tag) = event else {
            continue;
        };
        let core_tag = tag.as_ref().filter(|t| t.handle == "tag:yaml.org,2002:");
        let is_null_tag = core_tag.is_some_and(|t| t.suffix == "null");
        let legacy_null = matches!(&*value, "null" | "Null" | "NULL" | "~");
        let quote = style == ScalarStyle::Plain
            && !is_null_tag
            && (tag.is_some() && (legacy_null || value.is_empty())
                || value.eq_ignore_ascii_case("null") && !legacy_null);
        if is_null_tag && style == ScalarStyle::Plain && !legacy_null {
            return Err(());
        }
        // A quoted !!null, or a null spelling explicitly tagged as another
        // scalar type, was passed as text to a legacy string field.
        if is_null_tag && style != ScalarStyle::Plain || quote && core_tag.is_some() {
            let start = span.tag_start().and_then(|m| m.byte_offset()).ok_or(())?;
            let end = input[start..]
                .find(|c: char| c.is_whitespace() || matches!(c, ',' | ']' | '}'))
                .map_or(input.len(), |n| start + n);
            output.push_str(input.get(copied..start).ok_or(())?);
            copied = end;
        }
        if quote {
            let range = span.byte_range().ok_or(())?;
            output.push_str(input.get(copied..range.start).ok_or(())?);
            if range.is_empty() {
                output.push(' ');
            }
            output.push('\'');
            output.push_str(&value);
            output.push('\'');
            copied = range.end;
        }
    }
    if copied == 0 {
        return Ok(Cow::Borrowed(input));
    }
    output.push_str(input.get(copied..).ok_or(())?);
    Ok(Cow::Owned(output))
}

/// All persisted roots are records. An absent document was historically an
/// empty record, while an explicit YAML null was a corrupt record. Keep the
/// distinction so a failed load cannot authorize overwriting such a file.
pub(crate) fn parse<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ()> {
    let text = legacy_text(bytes)?;
    match serde_saphyr::from_str_with_options::<Option<T>>(&text, options()).map_err(|_| ())? {
        Some(value) => Ok(value),
        None => {
            let text = text.trim_start_matches('\u{feff}');
            let empty = text.lines().all(|line| {
                matches!(
                    line.split('#').next().unwrap_or("").trim(),
                    "" | "---" | "..."
                )
            });
            if !empty {
                return Err(());
            }
            serde_saphyr::from_str_with_options("{}", options()).map_err(|_| ())
        }
    }
}

/// Validate required record and list fields after typed decoding. Callers
/// supply a redacted shape so credential values do not enter the JSON tree.
pub(crate) fn validate_collections(
    input: &[u8],
    shape: impl FnOnce() -> Result<serde_json::Value, serde_json::Error>,
) -> Result<(), ()> {
    if !input.contains(&b'~') && !input.windows(4).any(|w| w.eq_ignore_ascii_case(b"null")) {
        return Ok(());
    }
    let doc = nodes::Document::parse(std::str::from_utf8(input).map_err(|_| ())?)?;
    if doc.contains_explicit_null() {
        doc.validate_collections(0, &shape().map_err(|_| ())?)?;
    }
    Ok(())
}
