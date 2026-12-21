//! Shared document loading for user configuration edits. Each editor holds its resolved
//! write lock across the read, domain-specific changes and atomic publication.

pub(super) mod marketplace;
pub(super) mod mcp;
pub(super) mod plugin;

/// Group child settings without rendering an empty parent table header.
pub fn new_implicit_table() -> toml_edit::Table {
    let mut table = toml_edit::Table::new();
    table.set_implicit(true);
    table
}

pub(crate) fn read_or_create_config_document(
    config_path: Option<&std::path::Path>,
) -> std::io::Result<toml_edit::DocumentMut> {
    let Some(config_path) = config_path else {
        return Ok(toml_edit::DocumentMut::new());
    };
    match std::fs::read_to_string(config_path) {
        Ok(raw) => raw
            .parse::<toml_edit::DocumentMut>()
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(toml_edit::DocumentMut::new()),
        Err(err) => Err(err),
    }
}
