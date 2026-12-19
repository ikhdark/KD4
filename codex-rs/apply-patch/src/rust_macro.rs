//! Resolve the syntactic path of a candidate standard macro. Rust permits
//! whitespace and comments between path components, even after leading `::`.
use tree_sitter::Node;

pub(crate) fn standard_name<'a>(
    target: Node<'_>,
    source: &'a str,
    roots: &[&str],
) -> Option<&'a str> {
    let text = |node: Node<'_>| node.utf8_text(source.as_bytes()).ok();
    let name = if target.kind() == "scoped_identifier" {
        let Some(path) = target.child_by_field_name("path") else {
            // Keep the formatting guard's existing absolute bare-name form.
            if !roots.contains(&"::") {
                return None;
            }
            return text(target.child_by_field_name("name")?);
        };
        let root = if path.kind() == "scoped_identifier"
            && path.child_by_field_name("path").is_none()
        {
            // Leading :: is part of the standard crate name's path node.
            path.child_by_field_name("name")?
        } else {
            path
        };
        if !roots.contains(&text(root)?) {
            return None;
        }
        target.child_by_field_name("name")?
    } else {
        target
    };
    text(name)
}
