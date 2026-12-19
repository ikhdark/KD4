//! Static ECMAScript binding evidence, never a claim about runtime exports.
use tree_sitter::Node;

pub(super) fn key(node: Node<'_>) -> Option<Node<'_>> {
    let key = match node.kind() {
        "pair" => node.child_by_field_name("key")?,
        "field_definition" => node.child_by_field_name("property")?,
        "assignment_expression" => {
            let left = node.child_by_field_name("left")?;
            let mut base = left;
            while base.kind() == "member_expression" {
                base = base.child_by_field_name("object")?;
            }
            return (left.kind() == "member_expression" && base.kind() == "identifier").then_some(left);
        }
        _ => node.child_by_field_name("name")?,
    };
    matches!(key.kind(), "identifier" | "property_identifier" | "private_property_identifier")
        .then_some(key)
}

pub(super) fn value(node: Node<'_>) -> Option<Node<'_>> {
    let mut value = node.child_by_field_name(if node.kind() == "assignment_expression" {
        "right"
    } else {
        "value"
    })?;
    while matches!(value.kind(), "parenthesized_expression" | "as_expression"
        | "satisfies_expression" | "non_null_expression")
    {
        let mut cursor = value.walk();
        value = value.named_children(&mut cursor).find(|child| !child.is_extra())?;
    }
    Some(value)
}

pub(super) fn kind(node: Node<'_>) -> Option<&'static str> {
    key(node)?;
    match value(node)?.kind() {
        "arrow_function" | "function_expression" | "generator_function" => Some("function"),
        "class" => Some("class"),
        "object" => Some("object"),
        "call_expression" if node.kind() == "variable_declarator" => Some("binding"),
        _ => None,
    }
}

// Parentheses and type assertions do not introduce a second enclosing item.
pub(super) fn unbound(node: Node<'_>) -> bool {
    let mut parent = node.parent();
    while let Some(wrapper) = parent.filter(|p| matches!(p.kind(),
        "parenthesized_expression" | "as_expression" | "satisfies_expression" | "non_null_expression"))
    {
        parent = wrapper.parent();
    }
    !parent.is_some_and(|p| matches!(p.kind(), "variable_declarator" | "pair"
        | "assignment_expression" | "field_definition" | "public_field_definition")
        && key(p).is_some() && value(p) == Some(node))
}
