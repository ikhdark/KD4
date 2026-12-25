//! Names the compression family: shared suffixes, the log target, re-exports.

mod locks;
mod materialize;
mod metrics;
mod movement;
mod path;
mod reader;
mod representation_identity;
mod worker;

pub use movement::lock_rollout_moves;
pub use movement::move_rollout_to_directory;
pub use movement::move_rollout_to_directory_with_owner;
pub use crate::compression::representation_identity::open_regular_rollout_identity_file;
use crate::compression::representation_identity::open_rollout_duplicate;
use crate::compression::representation_identity::remove_owned_rollout_file;
use crate::compression::representation_identity::require_rollout_identity;
pub use movement::restore_staged_rollout_no_replace;
pub use crate::compression::representation_identity::rollout_files_same_identity;
use crate::compression::representation_identity::rollout_handles_same_identity;
use crate::compression::representation_identity::rollouts_have_identical_bytes;
pub use movement::try_lock_rollout_moves;
pub use path::existing_rollout_path;
pub(crate) use path::parse_rollout_file_name;
pub use path::plain_rollout_path;
pub use path::try_existing_rollout_path;
pub use reader::RolloutLineReader;
pub(crate) use reader::open_rollout_file_with_retry;
pub use reader::open_rollout_line_reader;
pub(crate) use reader::scan_input;
pub use locks::try_lock_rollout_for_maintenance;
pub use representation_identity::rollout_files_for_deletion;
pub use worker::RolloutCompressionWorker;
pub use worker::spawn_rollout_compression_worker;
pub(crate) use locks::RolloutAppendLock;
pub(crate) use locks::RolloutWriteLock;
pub(crate) use locks::lock_rollout_before_append_blocking;
pub(crate) use locks::lock_rollout_for_write_blocking;
pub(crate) use locks::prepare_rollout_source_fence;
pub(crate) use materialize::lock_rollout_for_append_blocking;
pub(crate) use materialize::materialize_rollout_for_append_locked;
pub(crate) use path::RolloutFile;
pub(crate) use path::compressed_rollout_path;
pub use path::existing_rollout_path_blocking;
pub(crate) use path::file_modified_time;
#[cfg(windows)]
use locks::cleanup_orphan_rollout_lock;
use locks::open_lock_file;
use locks::open_rollout_lock_file;
use locks::try_lock_rollout_for_compression;
use representation_identity::reconcile_append_representations;

const LOG_TARGET: &str = module_path!();

const TEMP_SUFFIX: &str = ".tmp";
