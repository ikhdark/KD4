//! Owns what a client is told that still sends a request this server no longer has.

const REMOVED_REQUESTS: &[(&str, &str)] = &[
    ("app/installed", "nothing reports which apps are installed"),
    ("account/usage/read", "read account/rateLimits/read instead"),
    ("experimentalFeature/enablement/set", "set the feature in config.toml instead"),
    ("fuzzyFileSearch", "use fuzzyFileSearch/sessionStart instead"),
    ("getConversationSummary", "use thread/read instead"),
    ("modelProvider/capabilities/read", "there is one model provider"),
    ("plugin/share/delete", PLUGINS_ARE_NOT_SHARED),
    ("plugin/share/list", PLUGINS_ARE_NOT_SHARED),
    ("plugin/share/save", PLUGINS_ARE_NOT_SHARED),
    ("plugin/share/updateTargets", PLUGINS_ARE_NOT_SHARED),
    ("remoteControl/pairing/status", "use remoteControl/client/list instead"),
    ("thread/shellCommand", "send the command as a message instead"),
];

const PLUGINS_ARE_NOT_SHARED: &str = "KD4 does not share plugins; nothing was changed";

pub(super) fn removed_request_hint(method: &str) -> Option<&'static str> {
    REMOVED_REQUESTS
        .iter()
        .find(|(removed, _)| *removed == method)
        .map(|(_, hint)| *hint)
}
