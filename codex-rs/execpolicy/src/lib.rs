//! Parse sources into policies and evaluate command and network rules. Evaluation
//! does not persist an approval; `amend` owns appending an allow rule to disk.

pub(crate) mod amend;
pub(crate) mod decision;
pub(crate) mod error;
pub(crate) mod execpolicycheck;
mod executable_name;
mod network_rule;
pub(crate) mod parser;
pub(crate) mod policy;
pub mod rule;

pub use amend::AmendError;
pub use amend::blocking_append_allow_prefix_rule;
pub use decision::Decision;
pub use error::Error;
pub use error::ErrorLocation;
pub use error::Result;
pub use error::TextPosition;
pub use error::TextRange;
pub use execpolicycheck::ExecPolicyCheckCommand;
pub use parser::PolicyParser;
pub use parser::read_policy_file;
pub use policy::Evaluation;
pub use policy::MatchOptions;
pub use policy::Policy;
pub use network_rule::NetworkRuleProtocol;
pub use rule::PatternToken;
pub use rule::PrefixPattern;
pub use rule::PrefixRule;
pub use rule::RuleMatch;
pub use rule::RuleRef;
