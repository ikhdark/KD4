//! Executable parts of a page shared by edit selection, generated-page attribution and browser loads.

/// Browser event handler attributes, not arbitrary attributes beginning with "on" (e.g. "once").
const EVENTS: &[&str] = &[
    "abort", "afterprint", "animationcancel", "animationend", "animationiteration", "animationstart", "auxclick",
    "beforeinput", "beforematch", "beforeprint", "beforetoggle", "beforeunload", "blur", "cancel", "canplay",
    "canplaythrough", "change", "click", "close", "command", "compositionend", "compositionstart", "compositionupdate",
    "contextlost", "contextmenu", "contextrestored", "copy", "cuechange", "cut", "dblclick", "devicemotion",
    "deviceorientation", "drag", "dragend", "dragenter", "dragleave", "dragover", "dragstart", "drop",
    "durationchange", "emptied", "ended", "error", "focus", "focusin", "focusout", "formdata", "fullscreenchange",
    "fullscreenerror", "gamepadconnected", "gamepaddisconnected", "gotpointercapture", "hashchange", "input",
    "invalid", "keydown", "keypress", "keyup", "languagechange", "load", "loadeddata", "loadedmetadata",
    "loadstart", "lostpointercapture", "message", "messageerror", "mousedown", "mouseenter", "mouseleave",
    "mousemove", "mouseout", "mouseover", "mouseup", "mousewheel", "offline", "online", "pagehide", "pageshow",
    "paste", "pause", "play", "playing", "pointercancel", "pointerdown", "pointerenter", "pointerleave",
    "pointermove", "pointerout", "pointerover", "pointerrawupdate", "pointerup", "popstate", "progress",
    "ratechange", "rejectionhandled", "reset", "resize", "scroll", "scrollend", "search", "securitypolicyviolation",
    "seeked", "seeking", "select", "selectionchange", "selectstart", "slotchange", "stalled", "storage",
    "submit", "suspend", "timeupdate", "toggle", "touchcancel", "touchend", "touchmove", "touchstart",
    "transitioncancel", "transitionend", "transitionrun", "transitionstart", "unhandledrejection", "unload",
    "volumechange", "waiting", "webkitanimationend", "webkitanimationiteration", "webkitanimationstart",
    "webkittransitionend", "wheel",
];

pub(super) enum Script<'a> {
    Inline(&'a str),
    External(&'a str),
    Handler,
}

pub fn has_script(page: &str) -> bool {
    scripts(page).into_iter().any(|script| !matches!(script, Script::External(_)))
}

/// Scan tags, skipping comments, quoted attribute contents, inert templates and raw text.
pub(super) fn scripts(page: &str) -> Vec<Script<'_>> {
    let lower = page.to_ascii_lowercase();
    let mut text = lower.as_str();
    let mut scripts = Vec::new();
    let mut templates = 0usize;
    while let Some((_, tag)) = text.split_once('<') {
        text = tag;
        if let Some(comment) = tag.strip_prefix("!--") {
            text = comment.split_once("-->").map_or("", |(_, rest)| rest);
            continue;
        }
        if tag.starts_with(['!', '?', '/']) {
            if tag.strip_prefix("/template").is_some_and(|rest| rest.starts_with('>') || rest.starts_with(char::is_whitespace)) {
                templates = templates.saturating_sub(1);
            }
            text = tag.split_once('>').map_or("", |(_, rest)| rest);
            continue;
        }
        if !tag.starts_with(|ch: char| ch.is_ascii_alphabetic()) {
            continue;
        }
        let Some(end) = tag.find(|ch: char| ch.is_whitespace() || matches!(ch, '>' | '/')) else { break };
        let name = &tag[..end];
        text = &tag[end..];
        let (mut src, mut kind, mut handler) = (None, None, false);
        loop {
            text = text.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
            if let Some(rest) = text.strip_prefix('>') {
                text = rest;
                break;
            }
            // ASCII case folding preserves byte offsets. Parse the original spelling so that
            // case-sensitive script paths and inline bodies are not folded with tag names.
            let original = &page[page.len() - text.len()..];
            let Some((key, value, rest)) = attribute(original) else { return scripts };
            text = &lower[lower.len() - rest.len()..];
            match key.to_ascii_lowercase().as_str() {
                "src" if src.is_none() => src = Some(value),
                "type" if kind.is_none() => kind = Some(value.to_ascii_lowercase()),
                key if !value.is_empty() && key.strip_prefix("on").is_some_and(|event| EVENTS.contains(&event)) => handler = true,
                _ => {}
            }
        }
        if name == "template" {
            templates += 1;
        }
        if templates == 0 && handler {
            scripts.push(Script::Handler);
        }
        if !matches!(name, "script" | "textarea" | "title" | "style" | "noscript" | "iframe" | "xmp" | "noembed" | "noframes") {
            continue;
        }
        let close = format!("</{name}");
        let Some((at, _)) = text.match_indices(&close).find(|(at, _)| {
            text[*at + close.len()..].starts_with(|ch: char| ch.is_whitespace() || matches!(ch, '>' | '/'))
        }) else { break };
        let start = page.len() - text.len();
        let body = &page[start..start + at];
        text = text[at + close.len()..].split_once('>').map_or("", |(_, rest)| rest);
        if templates != 0 || name != "script" || !matches!(kind.as_deref().unwrap_or_default(),
            "" | "module" | "text/javascript" | "application/javascript" | "text/ecmascript" | "application/ecmascript"
            | "application/x-javascript" | "application/x-ecmascript" | "text/jscript" | "text/livescript"
            | "text/x-javascript" | "text/x-ecmascript" | "text/javascript1.0" | "text/javascript1.1"
            | "text/javascript1.2" | "text/javascript1.3" | "text/javascript1.4" | "text/javascript1.5")
        {
            continue;
        }
        if let Some(src) = src {
            scripts.push(Script::External(src));
        } else if !body.trim().is_empty() {
            scripts.push(Script::Inline(body));
        }
    }
    scripts
}

/// The value can itself contain '>' or text resembling an event attribute.
fn attribute(text: &str) -> Option<(&str, &str, &str)> {
    let end = text.find(|ch: char| ch.is_whitespace() || matches!(ch, '=' | '/' | '>'))?;
    let name = &text[..end];
    let rest = text[end..].trim_start();
    let Some(value) = rest.strip_prefix('=') else { return Some((name, "", rest)) };
    let value = value.trim_start();
    let (value, rest) = match value.chars().next()? {
        quote @ ('"' | '\'') => value[1..].split_once(quote)?,
        _ => value.split_at(value.find(|ch: char| ch.is_whitespace() || ch == '>')?),
    };
    Some((name, value.trim(), rest))
}
