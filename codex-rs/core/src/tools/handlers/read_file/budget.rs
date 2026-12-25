//! Owns how much of a file one read may deliver.

// Path-only reads are previews, not an implicit request to fill the context.
// Sized so typical source and docs files arrive whole: six 2026-10-28
// sessions cut 40 previews at 2,000 tokens (29 were files under 16 KiB) and
// each recovery read cost a model round trip. Still bounded by the cell.
pub(super) const DEFAULT_FILE_READ_TOKEN_CEILING: usize = 8_000;

// The former fixed preview: small cell budgets never shrink a script preview.
pub(super) const MIN_FILE_READ_PREVIEW_TOKENS: usize = 2_000;
