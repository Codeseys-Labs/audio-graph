//! Index collection boundaries and anchors without materializing a second copy
//! of credential strings. serde-saphyr exposes the underlying parser events.
use serde_saphyr::granit_parser::{Event, Parser, ScalarStyle};
use std::collections::HashMap;

pub(crate) struct Node<'a> {
    pub(crate) event: Event<'a>,
    explicit_null: bool,
    /// First node after this subtree.
    pub(crate) end: usize,
}

#[derive(Default)]
pub(crate) struct Document<'a> {
    pub(crate) nodes: Vec<Node<'a>>,
    anchors: HashMap<usize, usize>,
}

impl<'a> Document<'a> {
    pub(crate) fn parse(input: &'a str) -> Result<Self, ()> {
        let mut document = Self::default();
        let mut open = Vec::new();
        for event in Parser::new_from_str(input) {
            let (event, span) = event.map_err(|_| ())?;
            let index = document.nodes.len();
            let anchor = match &event {
                Event::Scalar(_, _, id, _) => *id,
                Event::Alias(_) => 0,
                Event::MappingStart(_, id, _) | Event::SequenceStart(_, id, _) => {
                    open.push(index);
                    *id
                }
                Event::MappingEnd | Event::SequenceEnd => {
                    let parent: usize = open.pop().ok_or(())?;
                    document.nodes[parent].end = index;
                    continue;
                }
                _ => continue,
            };
            if anchor != 0 {
                document.anchors.insert(anchor, index);
            }
            let explicit_null = matches!(&event, Event::Scalar(value, ScalarStyle::Plain, _, tag)
                if !span.is_empty() && matches!(value.as_ref(), "null" | "Null" | "NULL" | "~")
                    && tag.as_ref().is_none_or(|t| t.handle == "tag:yaml.org,2002:" && t.suffix == "null"));
            document.nodes.push(Node {
                explicit_null,
                event,
                end: index + 1,
            });
        }
        Ok(document)
    }

    pub(crate) fn resolve(&self, i: usize) -> Result<usize, ()> {
        match self.nodes.get(i).ok_or(())?.event {
            Event::Alias(id) => self.anchors.get(&id).copied().ok_or(()),
            _ => Ok(i),
        }
    }

    /// Saphyr can default an explicit null into an empty collection. Legacy
    /// Serde YAML accepted an omitted value here, but refused explicit null.
    /// Compare only collection-shaped destinations; nullable fields stay null.
    pub(super) fn validate_collections(
        &self,
        i: usize,
        shape: &serde_json::Value,
    ) -> Result<(), ()> {
        if !shape.is_array() && !shape.is_object() {
            return Ok(());
        }
        let i = self.resolve(i)?;
        let node = &self.nodes[i];
        if node.explicit_null {
            return Err(());
        }
        let mut child = i + 1;
        match (&node.event, shape) {
            (Event::MappingStart(..), serde_json::Value::Object(fields)) => {
                while child < node.end {
                    let key = self.resolve(child)?;
                    let value = self.nodes[child].end;
                    if value >= node.end {
                        return Err(());
                    }
                    if let Event::Scalar(name, ..) = &self.nodes[key].event
                        && let Some(field) = fields.get(name.as_ref())
                    {
                        self.validate_collections(value, field)?;
                    }
                    child = self.nodes[value].end;
                }
            }
            (Event::SequenceStart(..), serde_json::Value::Array(items)) => {
                for item in items {
                    if child >= node.end {
                        break;
                    }
                    self.validate_collections(child, item)?;
                    child = self.nodes[child].end;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn contains_explicit_null(&self) -> bool {
        self.nodes.iter().any(|node| node.explicit_null)
    }
}
