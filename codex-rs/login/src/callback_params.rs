//! Owns which `state` value of a login callback belongs to this login.

/// The issuer appends this for one kind of sign-in.
const LIFE_SCIENCES_OAUTH_STATE_SUFFIX: &str = ".onboarding_entrypoint=life_sciences";

pub(crate) fn callback_state_matches(callback_state: &str, expected_state: &str) -> bool {
    callback_state == expected_state
        || callback_state.strip_suffix(LIFE_SCIENCES_OAUTH_STATE_SUFFIX) == Some(expected_state)
}

