//! Owns what the model is told when it gives out work on its last answer without a plan.
//!
//! The user often replies to a report with "fix those", and the instructions say that this means
//! every point of it. Who gives out work decides what the task is. A long turn often does that
//! first, and without a plan part of the report stays undone.

mod answer;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use answer::Section;
use serde_json::Value as JsonValue;
use serde_json::json;
use std::collections::BTreeSet;

/// Fewer points than this do not get lost.
const WORTH_TELLING: usize = 5;
/// A longer report is shown by its headings.
const MOST_SHOWN: usize = 40;

const NO_PLAN: &str = concat!(
    "The user's message replies to your last answer, and you gave out work without a plan for these points of it. ",
    "Every point that the answer says to fix, add or change and the message takes up is part of the task. ",
    "Make a plan with a step for each of them, whoever does it. ",
    "Leave out what the answer keeps, has already done or only measures. ",
    "Its text, or a report that it links, can name more.",
);

/// Present from the first worker of a turn until the next request.
struct GaveOutWork;

/// Present once the turn has a plan, or was told that it has none.
struct Settled;

pub(crate) fn note_worker(turn: &TurnContext) {
    turn.extension_data.insert(GaveOutWork);
}

pub(super) fn note_plan(turn: &TurnContext) {
    turn.extension_data.insert(Settled);
}

/// Called before each request.
pub(crate) async fn without_plan(session: &Session, turn: &TurnContext) -> Option<String> {
    turn.extension_data.remove::<GaveOutWork>()?;
    if turn.extension_data.get::<Settled>().is_some() || turn.session_source.is_non_root_agent() {
        return None;
    }
    let (_, inputs) = session.plan_scope_inputs(&turn.sub_id, None).await.ok()?;
    let points = shown(&answer::sections(inputs.preceding_answer()?))?;
    turn.extension_data.insert(Settled);
    Some(format!("{NO_PLAN}\n{points}"))
}

/// Whether a point is work is for its author to read: the same report lists what to fix, what to
/// keep and what was measured. So each stands under its own heading.
fn shown(sections: &[Section]) -> Option<JsonValue> {
    let count = sections.iter().map(|section| section.points.len()).sum::<usize>();
    if count < WORTH_TELLING {
        return None;
    }
    let mut listed = Vec::<(&str, Vec<&str>)>::new();
    for section in sections.iter().filter(|section| !section.points.is_empty()) {
        let points = section.points.iter().map(String::as_str);
        match listed.iter_mut().find(|(heading, _)| *heading == section.heading) {
            Some((_, others)) => others.extend(points),
            None => listed.push((&section.heading, points.collect())),
        }
    }
    if count <= MOST_SHOWN {
        return Some(listed.into_iter().map(|(heading, points)| (heading.to_owned(), json!(points))).collect());
    }
    let headings = outline(sections);
    Some(if headings.is_empty() {
        let first = listed.into_iter().flat_map(|(_, points)| points).take(MOST_SHOWN).collect::<Vec<_>>();
        json!({"points": count, "first": first})
    } else {
        json!({"points": count, "headings": headings})
    })
}

/// The headings, down to the deepest level that still fits.
fn outline(sections: &[Section]) -> Vec<&str> {
    let levels = sections.iter().filter_map(|section| section.level).collect::<BTreeSet<_>>();
    let mut outline = Vec::new();
    for deepest in levels {
        let headings = sections.iter()
            .filter(|section| section.level.is_some_and(|level| level <= deepest))
            .map(|section| section.heading.as_str())
            .collect::<Vec<_>>();
        if headings.len() > MOST_SHOWN && !outline.is_empty() {
            break;
        }
        outline = headings;
    }
    outline.truncate(MOST_SHOWN);
    outline
}
