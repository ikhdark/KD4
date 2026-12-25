//! Owns which syntax nodes are indexed items, and as what kind.

use super::SourceKind;
use super::frontend_bindings;
use super::powershell;

pub(super) fn item_kind(
    node: tree_sitter::Node<'_>,
    language: SourceKind,
    selecting: bool,
    declaration: Option<powershell::Declaration<'_>>,
) -> Option<&'static str> {
    let rust = language == SourceKind::Rust;
    let typescript = language.is_typescript();
    let javascript = language.is_javascript();
    let shell = language == SourceKind::PowerShell;
    match node.kind() {
        _ if shell => declaration.map(|item| item.kind),
        "function_item" | "function_signature_item" => Some("fn"),
        "struct_item" => Some("struct"),
        "enum_item" => Some("enum"),
        "enum_variant" if selecting && rust => Some("variant"),
        "import_statement" | "import_from_statement" | "future_import_statement"
            if selecting => Some("import"),
        "assignment" if selecting && !rust && !javascript
            && node.child_by_field_name("left").is_some_and(|left| left.kind() == "identifier")
            && node.parent().is_some_and(|stmt| stmt.kind() == "expression_statement"
                && stmt.parent().is_some_and(|scope| scope.kind() == "module"
                    || scope.kind() == "block" && scope.parent().is_some_and(|owner|
                        owner.kind() == "class_definition"))) => Some("binding"),
        "trait_item" => Some("trait"),
        "impl_item" => Some("impl"),
        "mod_item" => Some("mod"),
        "const_item" => Some("const"),
        "static_item" => Some("static"),
        "type_item" | "associated_type" => Some("type"),
        "union_item" => Some("union"),
        "macro_definition" => Some("macro"),
        "foreign_mod_item" => Some("extern"),
        "extern_crate_declaration" => Some("extern_crate"),
        "use_declaration" => Some("use"),
        "function_definition" => Some("def"),
        "class_definition" => Some("class"),
        "function_declaration" | "generator_function_declaration" if javascript => Some("function"),
        "property_signature" if typescript => Some("field"),
        "public_field_definition" if typescript =>
            frontend_bindings::kind(node).or(Some("field")),
        "interface_declaration" if typescript => Some("interface"),
        "type_alias_declaration" if typescript => Some("type"),
        "enum_declaration" if typescript => Some("enum"),
        "internal_module" | "module" if typescript && node.is_named() => Some("namespace"),
        "abstract_class_declaration" if typescript => Some("class"),
        "function_signature" if typescript => Some("function"),
        "method_signature" | "abstract_method_signature" if typescript => Some("method"),
        "class_declaration" if javascript => Some("class"),
        "method_definition" if javascript => Some("method"),
        "variable_declarator" | "pair" | "field_definition" | "assignment_expression"
            if javascript => frontend_bindings::kind(node),
        "arrow_function" | "function_expression" | "generator_function"
            if javascript && frontend_bindings::unbound(node) => Some("function_expression"),
        _ => None,
    }
}
