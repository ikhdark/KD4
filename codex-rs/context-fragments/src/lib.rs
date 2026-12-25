//! Context can travel in a user-role message without starting a turn. Keep fragment
//! markers and the rollback boundary shared by reconstructed and client histories.

mod additional_context;
mod budget;
mod code_mode_notification;
mod fragment;
mod rendered;
pub mod user_context;
mod user_turn;

pub use additional_context::APPLICATION_CONTEXT_OPEN;
pub use additional_context::AdditionalContextDeveloperFragment;
pub use additional_context::AdditionalContextUserFragment;
pub use additional_context::EXTERNAL_CONTEXT_OPEN;
pub use budget::MAX_MODEL_CONTEXT_TOKENS;
pub use budget::ModelContextBudget;
pub use code_mode_notification::is_code_mode_notification_id;
pub use code_mode_notification::new_code_mode_notification_id;
pub use fragment::ContextualUserFragment;
pub use fragment::FragmentRegistration;
pub use fragment::FragmentRegistrationProxy;
pub use rendered::RenderedContextFragment;
pub use user_turn::is_trusted_stable_context_id;
pub use user_turn::is_user_input_item_id;
pub use user_turn::is_user_turn_boundary;
