//! Setting or removing a value at a path while preserving comments and layout.

use toml_edit::DocumentMut;
use toml_edit::Item as TomlItem;
use toml_edit::Table as TomlTable;
use toml_edit::value;

use super::builder::ConfigEdit;
use super::layout::TablePolicy;
use super::layout::coerce_to_table;
use super::layout::preserve_decor;
use super::project_trust::set_project_trust_level;

pub(super) struct ConfigDocument<'a> {
    pub(super) doc: &'a mut DocumentMut,
}

#[derive(Copy, Clone)]
enum TraversalMode {
    Create,
    Existing,
}

impl<'a> ConfigDocument<'a> {
    pub(super) fn new(doc: &'a mut DocumentMut) -> Self {
        Self { doc }
    }

    pub(super) fn apply(&mut self, edit: &ConfigEdit) -> anyhow::Result<bool> {
        match edit {
            ConfigEdit::SetFeatureEnabled { key, enabled } => {
                let segments = ["features".to_string(), key.clone()];
                Ok(self.insert(&segments, value(*enabled)))
            }
            ConfigEdit::SetPath { segments, value } => Ok(self.insert(segments, value.clone())),
            ConfigEdit::ClearPath { segments } => Ok(self.remove(segments)),
            ConfigEdit::SetProjectTrustLevel { path, level } => {
                set_project_trust_level(self.doc, path.as_path(), *level)?;
                Ok(true)
            }
        }
    }

    fn insert(&mut self, segments: &[String], value: TomlItem) -> bool {
        let Some((last, parents)) = segments.split_last() else {
            return false;
        };

        let Some(parent) = self.descend(parents, TraversalMode::Create) else {
            return false;
        };

        let mut value = value;
        if let Some(existing) = parent.get(last) {
            preserve_decor(existing, &mut value);
        }
        parent[last] = value;
        true
    }

    fn remove(&mut self, segments: &[String]) -> bool {
        let Some((last, parents)) = segments.split_last() else {
            return false;
        };

        let Some(parent) = self.descend(parents, TraversalMode::Existing) else {
            return false;
        };

        parent.remove(last).is_some()
    }

    fn descend(&mut self, segments: &[String], mode: TraversalMode) -> Option<&mut TomlTable> {
        let mut current = self.doc.as_table_mut();

        for segment in segments {
            match mode {
                TraversalMode::Create => {
                    let item = current.entry(segment.as_str()).or_insert(TomlItem::None);
                    coerce_to_table(item, TablePolicy::ExplicitTable);
                    current = item.as_table_mut()?;
                }
                TraversalMode::Existing => {
                    let item = current.get_mut(segment.as_str())?;
                    if item.is_inline_table() {
                        coerce_to_table(item, TablePolicy::ExplicitTable);
                    }
                    current = item.as_table_mut()?;
                }
            }
        }

        Some(current)
    }
}
