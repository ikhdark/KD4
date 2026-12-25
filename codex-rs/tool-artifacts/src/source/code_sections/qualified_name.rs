//! Owns the qualified name of an item: its owners, its aliases, and what it inherits from them.

use std::collections::HashMap;
use std::time::Instant;

use super::SourceKind;
use super::WalkedSource;
use super::frontend_bindings;
use super::outline_budget::OutlineBudget;
use super::powershell;

/// Owner state collected along one walk.
#[derive(Default)]
pub(super) struct OwnerNames<'s> {
    // Borrow names along the current traversal path. PowerShell blocks need
    // no parent rewalk or inference about runtime command visibility.
    shell_owners: Vec<(u32, powershell::Declaration<'s>)>,
    test_contexts: HashMap<usize, (bool, bool)>,
}

/// The item to name, before its owners are known.
pub(super) struct NamedItem<'a, 's, 'tree> {
    pub(super) node: tree_sitter::Node<'tree>,
    pub(super) depth: u32,
    pub(super) kind: &'static str,
    pub(super) name: &'a str,
    pub(super) enclosure_only: bool,
    pub(super) declaration: Option<powershell::Declaration<'s>>,
}

#[derive(Default)]
pub(super) struct ItemIdentity {
    pub(super) qualified_name: String,
    pub(super) generic_alias: Option<String>,
    pub(super) trait_method_alias: Option<String>,
    /// An owner header used for the qualified name has errors.
    pub(super) owner_syntax_error: bool,
    pub(super) in_test_context: bool,
    pub(super) in_test_cfg: bool,
}

impl<'s> OwnerNames<'s> {
    pub(super) fn remember_test_context(&mut self, node: tree_sitter::Node<'_>, context: bool, cfg: bool) {
        self.test_contexts.insert(node.id(), (context, cfg));
    }

    /// Return None when the deadline or the outline budget ends the walk.
    pub(super) fn identify(
        &mut self,
        walked: WalkedSource<'_>,
        item: NamedItem<'_, 's, '_>,
        budget: &mut OutlineBudget<'_>,
    ) -> Option<ItemIdentity> {
        let WalkedSource { source, language, selecting, deadline, .. } = walked;
        let rust = language == SourceKind::Rust;
        let typescript = language.is_typescript();
        let javascript = language.is_javascript();
        let NamedItem { node, depth, kind, name, enclosure_only, declaration } = item;
        let mut in_test_context = false;
        let mut in_test_cfg = false;
        let mut syntax_error = false;
        let mut qualifiers = Vec::new();
        let mut trait_alias = None;
        let mut generic_owner = None;
        let mut ancestor = if let Some(item) = declaration {
            while self.shell_owners.last().is_some_and(|(owner_depth, _)| *owner_depth >= depth) {
                self.shell_owners.pop();
            }
            for (_, owner) in self.shell_owners.iter().rev() {
                budget.charge(owner.name.len().saturating_add(1))?;
                qualifiers.push(owner.name.to_owned());
                syntax_error |= owner.header_error;
            }
            self.shell_owners.push((depth, item));
            None
        } else {
            node.parent()
        };
        while let Some(parent) = ancestor {
            if Instant::now() >= deadline {
                return None;
            }
            if let Some(&(parent_test_context, parent_test_cfg)) = self.test_contexts.get(&parent.id()) {
                in_test_context |= parent_test_context;
                in_test_cfg |= parent_test_cfg;
            }
            if matches!(
                parent.kind(),
                "impl_item"
                    | "trait_item"
                    | "mod_item"
                    | "function_item"
                    | "class_definition"
                    | "function_definition"
            ) || (kind == "variant" && parent.kind() == "enum_item")
            || typescript
                && matches!(
                    parent.kind(),
                    "abstract_class_declaration"
                        | "interface_declaration"
                        | "type_alias_declaration"
                        | "internal_module"
                        | "module"
                )
                || javascript
                && matches!(
                    parent.kind(),
                    "class_declaration"
                        | "function_declaration"
                        | "generator_function_declaration"
                        | "method_definition"
                        | "variable_declarator"
                        | "pair"
                        | "assignment_expression"
                        | "field_definition"
                        | "public_field_definition"
                )
            {
                if parent.has_error() {
                    // Qualifiers also depend on recovered owner syntax. Inspect
                    // only the header: another method's broken body must not
                    // taint this item's otherwise sound identity.
                    let header_end = parent
                        .child_by_field_name("body")
                        .map_or(parent.end_byte(), |body| body.start_byte());
                    let mut header_cursor = parent.walk();
                    syntax_error |= parent
                        .children(&mut header_cursor)
                        .filter(|child| child.end_byte() <= header_end)
                        .any(|child| child.has_error() || child.is_missing());
                }
                let owner = if parent.kind() == "impl_item" {
                    parent.child_by_field_name("type")
                } else {
                    parent.child_by_field_name("name")
                        .or_else(|| javascript.then(|| frontend_bindings::key(parent)).flatten())
                };
                // A JavaScript destructuring pattern names no single owner.
                let owner = owner.filter(|owner| {
                    parent.kind() != "variable_declarator" || owner.kind() == "identifier"
                });
                if let Some(mut owner) = owner {
                    if parent.kind() == "impl_item"
                        && let Some(trait_name) = parent.child_by_field_name("trait")
                    {
                        budget.charge(owner.byte_range().len()
                            .saturating_add(trait_name.byte_range().len())
                            .saturating_add(8))?;
                        qualifiers.push(format!(
                            "<{} as {}>",
                            &source[owner.byte_range()],
                            &source[trait_name.byte_range()]
                        ));
                        if matches!(kind, "fn" | "type" | "const") && trait_alias.is_none() {
                            // Both the type and trait can contain generics;
                            // recover the type from grammar nodes, not text.
                            while owner.kind() == "generic_type" {
                                let Some(base) = owner.child_by_field_name("type") else {
                                    break;
                                };
                                owner = base;
                            }
                            budget.charge(owner.byte_range().len())?;
                            trait_alias = Some((
                                qualifiers.len() - 1,
                                source[owner.byte_range()].to_owned(),
                            ));
                        }
                        ancestor = parent.parent();
                        continue;
                    }
                    if selecting && parent.kind() == "impl_item" && owner.kind() == "generic_type"
                        && generic_owner.is_none()
                    {
                        generic_owner = Some((qualifiers.len(), owner.byte_range()));
                    }
                    // `impl<T> Type<T>` is addressed as Type::method.
                    while owner.kind() == "generic_type" {
                        let Some(base) = owner.child_by_field_name("type") else {
                            break;
                        };
                        owner = base;
                    }
                    budget.charge(owner.byte_range().len().saturating_add(2))?;
                    qualifiers.push(source[owner.byte_range()].to_owned());
                }
            }
            ancestor = parent.parent();
        }
        qualifiers.reverse();
        let qualifier_bytes = qualifiers.iter()
            .map(|part| part.len().saturating_add(2)).sum::<usize>();
        budget.charge(qualifier_bytes.saturating_mul(if trait_alias.is_some() { 3 } else { 1 }))?;
        let trait_method_alias = trait_alias.map(|(index, owner)| {
            let mut alias = qualifiers.clone();
            let index = alias.len() - index - 1;
            alias[index] = owner;
            alias.push(name.to_owned());
            alias.join("::")
        });
        // Keep outline names compatible while giving impl blocks a
        // selectable identity distinct from the type definition.
        qualifiers.push(if kind == "impl" {
            match node.child_by_field_name("trait") {
                Some(trait_name) => {
                    budget.charge(trait_name.byte_range().len().saturating_mul(2))?;
                    format!("impl {} for {name}", &source[trait_name.byte_range()])
                }
                None => format!("impl {name}"),
            }
        } else {
            name.to_owned()
        });
        let mut generic_alias = None;
        if let Some((index, range)) = generic_owner {
            budget.charge(qualifier_bytes.saturating_add(range.len()).saturating_add(name.len()))?;
            let position = qualifiers.len() - index - 2;
            let mut parts = qualifiers.iter().map(String::as_str).collect::<Vec<_>>();
            parts[position] = &source[range];
            generic_alias = Some(parts.join("::"));
        }
        let qualified_name = if enclosure_only || kind == "import" {
            String::new()
        } else {
            qualifiers.join(if rust { "::" } else { "." })
        };
        Some(ItemIdentity {
            qualified_name,
            generic_alias,
            trait_method_alias,
            owner_syntax_error: syntax_error,
            in_test_context,
            in_test_cfg,
        })
    }
}
