//! Keep forward-compatible credential fields on rewrite. A generic Serde value
//! would discard YAML tags, complex keys and the distinction between e.g.
//! .inf and ".inf". Walk the same parser's nodes and copy only retained fields.
use std::collections::HashSet;
use std::fmt::Write;

use serde_saphyr::granit_parser::{Event, ScalarStyle, Tag};

use super::{Code, LegacyCredentialError};
use crate::config_yaml::nodes::Document;

const INVALID: LegacyCredentialError = LegacyCredentialError(Code::CorruptRecord);

impl Document<'_> {
    /// Emit YAML flow collections. Resolve an alias to an omitted field at its
    /// first retained use and emit subsequent uses as aliases. This bounds the
    /// output by the input node count even when anchors are shared repeatedly.
    fn copy_node(
        &self,
        i: usize,
        out: &mut String,
        emitted: &mut HashSet<usize>,
        ancestors: &mut Vec<usize>,
    ) -> Result<(), LegacyCredentialError> {
        if ancestors.len() > 128 {
            return Err(INVALID);
        }
        let index = self.resolve(i).map_err(|_| INVALID)?;
        if index == 0 || ancestors.contains(&index) {
            return Err(INVALID);
        }
        let node = &self.nodes[index];
        let (id, tag) = match &node.event {
            Event::Scalar(_, _, id, tag)
            | Event::SequenceStart(_, id, tag)
            | Event::MappingStart(_, id, tag) => (*id, tag),
            _ => return Err(INVALID),
        };
        if id != 0 {
            if !emitted.insert(id) {
                write!(out, "*a{id}").map_err(|_| INVALID)?;
                return Ok(());
            }
            write!(out, "&a{id} ").map_err(|_| INVALID)?;
        }
        if let Some(tag) = tag {
            copy_tag(tag, out);
        }
        match &node.event {
            Event::Scalar(value, style, ..) => {
                // All implicit boolean, number and null spellings fit this
                // alphabet. Quote other text so block-only punctuation cannot
                // become YAML syntax inside a flow collection.
                if *style == ScalarStyle::Plain && value.is_empty() && tag.is_none() {
                    // Untagged empty plain scalars (including anchored ones like `a: &x`)
                    // represent YAML null, not empty strings.
                    out.push_str("null");
                } else if *style == ScalarStyle::Plain
                    && !value.is_empty()
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._+~-".contains(&b))
                {
                    out.push_str(value);
                } else {
                    out.push_str(&serde_json::to_string(value).map_err(|_| INVALID)?);
                }
            }
            collection => {
                ancestors.push(index);
                let map = matches!(collection, Event::MappingStart(..));
                out.push(if map { '{' } else { '[' });
                let mut child = index + 1;
                while child < node.end {
                    if child != index + 1 {
                        out.push_str(", ");
                    }
                    if map {
                        out.push_str("? ");
                    }
                    self.copy_node(child, out, emitted, ancestors)?;
                    child = self.nodes[child].end;
                    if map {
                        if child >= node.end {
                            return Err(INVALID);
                        }
                        out.push_str(" : ");
                        self.copy_node(child, out, emitted, ancestors)?;
                        child = self.nodes[child].end;
                    }
                }
                out.push(if map { '}' } else { ']' });
                ancestors.pop();
            }
        }
        Ok(())
    }
}

fn copy_tag(tag: &Tag, out: &mut String) {
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
    const TAG_ESCAPES: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b':')
        .remove(b'!')
        .remove(b'/')
        .remove(b'.');
    // Expand named tag handles so the result is independent of %TAG directives.
    out.push_str("!<");
    for part in [&tag.handle, &tag.suffix] {
        out.extend(utf8_percent_encode(part, TAG_ESCAPES));
    }
    out.push_str("> ");
}

/// The caller has already parsed the typed record and checked document count,
/// duplicates and parser budgets. Known subtrees are skipped by index.
pub(super) fn unknown_yaml_entries(
    bytes: Option<&[u8]>,
    known: &[&str],
) -> Result<String, LegacyCredentialError> {
    let input = std::str::from_utf8(bytes.unwrap_or_default()).map_err(|_| INVALID)?;
    let doc = Document::parse(input).map_err(|_| INVALID)?;
    let mut out = String::new();
    let mut emitted = HashSet::new();
    let mut ancestors = Vec::new();
    let Some(root) = doc.nodes.first() else {
        return Ok(out);
    };
    if !matches!(root.event, Event::MappingStart(..)) {
        // The typed parser accepts an empty document as an empty record.
        return if matches!(root.event, Event::Scalar(..)) {
            Ok(out)
        } else {
            Err(INVALID)
        };
    }
    let mut i = 1;
    while i < root.end {
        let key = doc.resolve(i).map_err(|_| INVALID)?;
        let value = doc.nodes[i].end;
        if value >= root.end {
            return Err(INVALID);
        }
        if let Event::Scalar(name, ..) = &doc.nodes[key].event
            && !known.contains(&name.as_ref())
        {
            doc.copy_node(i, &mut out, &mut emitted, &mut ancestors)?;
            // Separate alias keys (`*a1`) from the mapping colon so YAML parsers
            // do not consume `:` as part of the alias name.
            out.push_str(" : ");
            doc.copy_node(value, &mut out, &mut emitted, &mut ancestors)?;
            out.push('\n');
        }
        i = doc.nodes[value].end;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::{CredentialMigrationState, parse_yaml};

    #[test]
    fn alias_keys_keep_space_before_mapping_colon_and_reparse() {
        let yaml = b"future: &k key\n? *k\n: value\n";
        let preserved = unknown_yaml_entries(Some(yaml), &[]).expect("preserve unknown yaml");
        // The rewritten YAML must parse cleanly without swallowing `:` into the alias name.
        Document::parse(&preserved).expect("preserved alias-key YAML must remain valid");
        let parsed: serde_json::Value =
            crate::config_yaml::parse(preserved.as_bytes()).expect("reparse preserved YAML");
        assert_eq!(parsed["future"], "key");
        assert_eq!(parsed["key"], "value");
    }

    #[test]
    fn explicit_null_rejected_for_skip_serializing_migration_collections() {
        assert!(parse_yaml::<CredentialMigrationState>(Some(b"superseded_keys: null\n")).is_err());
        assert!(parse_yaml::<CredentialMigrationState>(Some(b"version: 1\n")).is_ok());
    }

    #[test]
    fn anchored_empty_plain_scalars_keep_null_semantics_while_quoted_stay_empty_strings() {
        let yaml = b"future: &a\nother: *a\nquoted: &q \"\"\nother_q: *q\n";
        let preserved = unknown_yaml_entries(Some(yaml), &[]).expect("preserve unknown yaml");
        assert_eq!(
            preserved,
            "future : &a1 null\nother : *a1\nquoted : &a2 \"\"\nother_q : *a2\n"
        );
        let doc = Document::parse(&preserved).expect("preserved YAML must parse cleanly");
        // Verify AST nodes directly: `future` / `other` resolve to plain `null`,
        // while `quoted` / `other_q` resolve to double-quoted empty strings.
        let mut by_key = std::collections::BTreeMap::new();
        let mut i = 1;
        while i < doc.nodes[0].end {
            let key = doc.resolve(i).unwrap();
            let val = doc.resolve(doc.nodes[i].end).unwrap();
            if let Event::Scalar(k, ..) = &doc.nodes[key].event {
                by_key.insert(k.to_string(), val);
            }
            i = doc.nodes[doc.nodes[i].end].end;
        }
        assert!(matches!(
            doc.nodes[by_key["future"]].event,
            Event::Scalar(ref s, ScalarStyle::Plain, ..) if s == "null"
        ));
        assert_eq!(by_key["other"], by_key["future"]);
        assert!(matches!(
            doc.nodes[by_key["quoted"]].event,
            Event::Scalar(ref s, ScalarStyle::DoubleQuoted, ..) if s.is_empty()
        ));
        assert_eq!(by_key["other_q"], by_key["quoted"]);
    }
}
