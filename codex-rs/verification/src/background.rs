//! Rank ready terminal owners, independently of a command's behavioral result.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub enum Priority {
    CheckProblem,
    CommandProblem,
    Check,
    Ordinary,
}

impl Priority {
    pub fn classify(check: bool, failed: bool, exit: Option<i32>, search: bool) -> Self {
        let problem = failed
            || match exit {
                Some(0) => false,
                Some(1) if !check && search => false,
                _ => true,
            };
        match (problem, check) {
            (true, true) => Self::CheckProblem,
            (true, false) => Self::CommandProblem,
            (false, true) => Self::Check,
            (false, false) => Self::Ordinary,
        }
    }
}
