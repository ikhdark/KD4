//! Owns how checklist steps relate: sub-steps, prerequisites and blocks, and which steps can go on now.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use codex_protocol::plan_tool::PlanItemArg;
use codex_protocol::plan_tool::StepStatus;
use codex_protocol::plan_tool::UpdatePlanArgs;
use serde::Deserialize;
use serde::Serialize;

use crate::plan_store::PlanLineage;
use crate::plan_store::PlanStepArg;
use crate::plan_store::checklist::step_id_matches;
use crate::plan_store::repair_rows::quoted_step;

const REFERENCE_HELP: &str =
    "name a row by its index (from 0) or by its ID from step_ids. No changes were made.";
const REORDER_HELP: &str =
    "Finish that first or in the same call. If the order is wrong, send plan with corrected needs. No changes were made.";
const WAIT_FOR_EACH_OTHER: &str =
    "wait for each other through under and needs, so none of them could ever finish. No changes were made.";
const OPEN_SUB_STEPS: &str =
    "A step with sub-steps closes by itself when they are completed. No changes were made.";
const NOTHING_TO_START: &str =
    "has no sub-step that can go on now. Start another step, or set a sub-step pending to lift its block. No changes were made.";
const ALL_PARTS_COMPLETED: &str =
    "is still open, but all of its sub-steps are completed. Name what is left as a further sub-step, or complete the step itself. No changes were made.";

/// What a step has beyond its text and status. Steps without any of it have no entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StepDetails {
    /// The step that this one is a part of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    /// The steps that must be completed before this one starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    needs: Vec<String>,
    /// Why the step cannot go on. The checklist itself shows it as pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) blocked: Option<String>,
}

/// How a call names another row of the same checklist.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub(super) enum StepRef {
    Index(usize),
    Id(String),
}

/// A row that `add` puts into the current checklist.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddedStep {
    step: String,
    #[serde(default)]
    status: StepStatus,
    under: Option<StepRef>,
    needs: Option<Vec<StepRef>>,
}

impl AddedStep {
    /// Whether any of these rows names another one by its position.
    pub(super) fn any_by_index(rows: &[Self]) -> bool {
        rows.iter().flat_map(|row| row.under.iter().chain(row.needs.iter().flatten()))
            .any(|reference| matches!(reference, StepRef::Index(_)))
    }
}

/// The rows that stay, with their references moved along. One to a dropped row goes with it.
pub(super) fn without_rows(rows: Vec<PlanStepArg>, drops: impl Fn(&str) -> bool) -> Vec<PlanStepArg> {
    let mut left = 0;
    let places = rows.iter().map(|row| {
        (!drops(&row.step)).then(|| { left += 1; left - 1 })
    }).collect::<Vec<_>>();
    let moved = |reference: StepRef| match reference {
        StepRef::Index(index) => places.get(index).copied().flatten().map(StepRef::Index),
        id => Some(id),
    };
    rows.into_iter().zip(&places).filter(|(_, place)| place.is_some()).map(|(mut row, _)| {
        row.under = row.under.and_then(&moved);
        row.needs = row.needs.map(|needs| needs.into_iter().filter_map(&moved).collect());
        row
    }).collect()
}

impl StepRef {
    /// The position that this names among rows with the given IDs.
    fn position(&self, ids: &[String], rows: usize) -> Result<usize, String> {
        let found = match self {
            Self::Index(index) => (*index < rows).then_some(*index),
            Self::Id(requested) => {
                let mut matches = ids.iter().enumerate()
                    .filter(|(_, id)| step_id_matches(id, requested))
                    .map(|(index, _)| index);
                matches.next().filter(|_| matches.next().is_none())
            }
        };
        found.ok_or_else(|| {
            let name = match self {
                Self::Index(index) => index.to_string(),
                Self::Id(id) => quoted_step(id),
            };
            format!("under or needs names {name}, which is no single row of this plan; {REFERENCE_HELP}")
        })
    }
}

/// The current rows with the added ones: a sub-step after its siblings, any other step at the end.
/// An index counts the current rows first and then the added ones.
pub(super) fn with_added_steps(
    current: Option<&UpdatePlanArgs>,
    lineage: &PlanLineage,
    added: Vec<AddedStep>,
) -> Result<Vec<PlanStepArg>, String> {
    let current = current.map_or(&[][..], |plan| &plan.plan);
    let ids = current.iter().map(|row| lineage.step_id(&row.step)).collect::<Vec<_>>();
    let rows = current.len() + added.len();
    let graph = StepGraph::new(lineage, current);
    let mut parents = (0..current.len())
        .map(|row| graph.as_ref().and_then(|graph| graph.parents[row]))
        .collect::<Vec<_>>();
    for row in &added {
        parents.push(row.under.as_ref().map(|under| under.position(&ids, rows)).transpose()?);
    }
    let below = |row: usize, ancestor: usize| {
        std::iter::successors(parents[row], |above| parents[*above]).take(rows).any(|above| above == ancestor)
    };
    let mut order = (0..current.len()).collect::<Vec<_>>();
    for (row, parent) in parents.iter().enumerate().skip(current.len()) {
        let after = parent.and_then(|parent| {
            order.iter().rposition(|placed| *placed == parent || below(*placed, parent))
        });
        order.insert(after.map_or(order.len(), |position| position + 1), row);
    }
    let mut places = vec![0; rows];
    for (place, row) in order.iter().enumerate() {
        places[*row] = place;
    }
    let mut placed = current.iter()
        .map(|row| Some(PlanStepArg::kept(&row.step, row.status)))
        .collect::<Vec<_>>();
    for (offset, row) in added.into_iter().enumerate() {
        let needs = row.needs.map(|needs| {
            needs.iter().map(|need| Ok(StepRef::Index(places[need.position(&ids, rows)?])))
                .collect::<Result<Vec<_>, String>>()
        }).transpose()?;
        placed.push(Some(PlanStepArg {
            under: parents[current.len() + offset].map(|parent| StepRef::Index(places[parent])),
            needs,
            ..PlanStepArg::kept(&row.step, row.status)
        }));
    }
    Ok(order.into_iter().filter_map(|row| placed[row].take()).collect())
}

/// One checklist with its relations, by position.
struct StepGraph<'a> {
    ids: Vec<String>,
    parents: Vec<Option<usize>>,
    children: Vec<Vec<usize>>,
    needs: Vec<Vec<usize>>,
    blocked: Vec<Option<&'a str>>,
}

impl<'a> StepGraph<'a> {
    /// `None` for a flat checklist, which has nothing to relate.
    fn new(lineage: &'a PlanLineage, rows: &[PlanItemArg]) -> Option<Self> {
        if lineage.step_details.is_empty() {
            return None;
        }
        let ids = rows.iter().map(|row| lineage.step_id(&row.step)).collect::<Vec<_>>();
        let places = ids.iter().enumerate().map(|(row, id)| (id.as_str(), row)).collect::<HashMap<_, _>>();
        let details = ids.iter().map(|id| lineage.step_details.get(id)).collect::<Vec<_>>();
        let place = |id: &String| places.get(id.as_str()).copied();
        let parents = details.iter()
            .map(|details| details.and_then(|details| place(details.parent.as_ref()?)))
            .collect::<Vec<_>>();
        let needs = details.iter()
            .map(|details| details.iter().flat_map(|details| &details.needs).filter_map(place).collect())
            .collect();
        let blocked = details.iter().map(|details| details.and_then(|details| details.blocked.as_deref())).collect();
        let mut children = vec![Vec::new(); rows.len()];
        for (row, parent) in parents.iter().enumerate() {
            if let Some(parent) = parent {
                children[*parent].push(row);
            }
        }
        drop(places);
        Some(Self { ids, parents, children, needs, blocked })
    }

    fn is_parent(&self, row: usize) -> bool {
        !self.children[row].is_empty()
    }

    /// The steps that this one is a part of, nearest first. Ends even where stored links form a ring.
    fn above(&self, row: usize) -> impl Iterator<Item = usize> {
        std::iter::successors(self.parents[row], |above| self.parents[*above]).take(self.ids.len())
    }

    fn leaves_below(&self, row: usize) -> impl Iterator<Item = usize> {
        (0..self.ids.len()).filter(move |leaf| !self.is_parent(*leaf) && self.above(*leaf).any(|above| above == row))
    }

    /// The unfinished prerequisites of a step and of the steps that it is a part of.
    fn unmet(&self, row: usize, rows: &[PlanItemArg]) -> BTreeSet<usize> {
        std::iter::once(row).chain(self.above(row))
            .flat_map(|row| &self.needs[row])
            .copied()
            .filter(|need| rows[*need].status != StepStatus::Completed)
            .collect()
    }

    /// The blocked steps that stop this one: itself, or one that it is a part of.
    fn blocks(&self, row: usize) -> impl Iterator<Item = usize> {
        std::iter::once(row).chain(self.above(row)).filter(|row| self.blocked[*row].is_some())
    }

    fn can_go_on(&self, row: usize, rows: &[PlanItemArg]) -> bool {
        rows[row].status != StepStatus::Completed
            && self.blocks(row).next().is_none()
            && self.unmet(row, rows).is_empty()
    }

    /// Rows that could never be completed, because each waits for another one of them.
    fn deadlocked(&self) -> Vec<usize> {
        let mut open = (0..self.ids.len()).collect::<BTreeSet<_>>();
        loop {
            let free = open.iter().copied().filter(|row| {
                !std::iter::once(*row).chain(self.above(*row))
                    .flat_map(|row| &self.needs[row])
                    .chain(&self.children[*row])
                    .any(|before| open.contains(before))
            }).collect::<Vec<_>>();
            if free.is_empty() {
                return open.into_iter().collect();
            }
            for row in free {
                open.remove(&row);
            }
        }
    }
}

fn quoted_rows(rows: &[PlanItemArg], positions: impl IntoIterator<Item = usize>) -> String {
    const SHOWN: usize = 4;
    let mut names = positions.into_iter()
        .map(|row| format!("{row} {}", quoted_step(&rows[row].step)))
        .collect::<Vec<_>>();
    let omitted = names.len().saturating_sub(SHOWN);
    names.truncate(SHOWN);
    if omitted != 0 {
        names.push(format!("and {omitted} more"));
    }
    names.join(", ")
}

/// A step that was reported as unable to go on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlockedStep {
    index: usize,
    reason: String,
}

/// An open step that cannot start before others finish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WaitingStep {
    index: usize,
    r#for: Vec<usize>,
}

/// The parts of an open step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubSteps {
    index: usize,
    steps: Vec<usize>,
}

/// What the open steps can do now, by position. Steps with sub-steps are no work of their own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StepStates {
    pub(super) ready: Vec<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) blocked: Vec<BlockedStep>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    waiting: Vec<WaitingStep>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sub_steps: Vec<SubSteps>,
}

impl BlockedStep {
    pub(super) fn index(&self) -> usize {
        self.index
    }
}

impl StepStates {
    pub(super) fn is_parent(&self, index: usize) -> bool {
        self.sub_steps.iter().any(|row| row.index == index)
    }

    pub(super) fn block(&self, index: usize) -> Option<&str> {
        self.blocked.iter().find(|row| row.index == index).map(|row| row.reason.as_str())
    }

    pub(super) fn waits_for(&self, index: usize) -> Option<&[usize]> {
        self.waiting.iter().find(|row| row.index == index).map(|row| row.r#for.as_slice())
    }
}

impl PlanLineage {
    /// `None` when there is nothing to say beyond the rows: a flat checklist, or one with no open step.
    pub fn step_states(&self, plan: &UpdatePlanArgs) -> Option<StepStates> {
        let rows = plan.plan.as_slice();
        let graph = StepGraph::new(self, rows)?;
        let mut states = StepStates::default();
        for (index, row) in rows.iter().enumerate() {
            if row.status == StepStatus::Completed {
                continue;
            }
            if let Some(reason) = graph.blocked[index] {
                states.blocked.push(BlockedStep { index, reason: reason.to_owned() });
            }
            if graph.is_parent(index) {
                states.sub_steps.push(SubSteps { index, steps: graph.children[index].clone() });
            } else if graph.can_go_on(index, rows) {
                states.ready.push(index);
            } else if graph.blocked[index].is_none() {
                let mut waits = graph.unmet(index, rows);
                waits.extend(graph.blocks(index));
                states.waiting.push(WaitingStep { index, r#for: waits.into_iter().collect() });
            }
        }
        (states != StepStates::default()).then_some(states)
    }

    /// Set or lift the block of a step. Starting a step also lifts the blocks of what it is a part of.
    pub(super) fn set_block(&mut self, step_id: &str, reason: Option<String>, starts: bool) {
        if let Some(reason) = reason {
            self.step_details.entry(step_id.to_owned()).or_default().blocked = Some(reason);
            return;
        }
        let mut next = Some(step_id.to_owned());
        for _ in 0..=self.step_details.len() {
            let Some(details) = next.as_ref().and_then(|id| self.step_details.get_mut(id)) else { break };
            details.blocked = None;
            next = details.parent.clone().filter(|_| starts);
        }
        self.step_details.retain(|_, details| *details != StepDetails::default());
    }

    fn parent_of(&self, step_id: &String) -> Option<&String> {
        self.step_details.get(step_id)?.parent.as_ref()
    }

    /// Whether the rows or the stored checklist relate any steps.
    pub(super) fn relates_steps(&self, rows: &[PlanStepArg]) -> bool {
        !self.step_details.is_empty() || rows.iter().any(|row| row.under.is_some() || row.needs.is_some())
    }

    /// Take over the relations that the rows state. A row that states none keeps what it had, and a
    /// link to a replaced step follows to the steps that continue it.
    pub(super) fn relate_steps(
        &mut self,
        previous: Option<(&PlanLineage, &UpdatePlanArgs)>,
        rows: &[PlanStepArg],
    ) -> Result<(), String> {
        let earlier = previous.into_iter()
            .flat_map(|(lineage, plan)| plan.plan.iter().map(|row| lineage.step_id(&row.step)))
            .collect::<HashSet<_>>();
        let ids = rows.iter().map(|row| self.step_id(&row.step)).collect::<Vec<_>>();
        let mut successors = HashMap::<&str, Vec<&String>>::new();
        for (row, id) in rows.iter().zip(&ids) {
            for source in &row.continues {
                successors.entry(source).or_default().push(id);
            }
        }
        let now = |old: &String| -> Vec<String> {
            if ids.contains(old) {
                return vec![old.clone()];
            }
            successors.get(old.as_str()).into_iter().flatten().map(|id| (*id).clone()).collect()
        };
        let mut related = BTreeMap::new();
        for (row, id) in rows.iter().zip(&ids) {
            // A row that was there before keeps its own place, whatever it takes over.
            let sources = if earlier.contains(id) { vec![id] } else { row.continues.iter().collect() };
            let parent = match &row.under {
                Some(under) => Some(ids[under.position(&ids, ids.len())?].clone()),
                None => sources.iter().find_map(|source| {
                    // A row that takes over a phase with its parts stands where the phase stood.
                    let above = std::iter::successors(self.parent_of(source), |above| self.parent_of(above))
                        .take(self.step_details.len()).collect::<Vec<_>>();
                    let taken = above.iter().rposition(|above| row.continues.contains(above)).map_or(0, |last| last + 1);
                    let mut now = now(above.get(taken)?);
                    (now.len() == 1).then(|| now.remove(0))
                }),
            };
            let mut needs = match &row.needs {
                Some(needs) => needs.iter()
                    .map(|need| Ok(ids[need.position(&ids, ids.len())?].clone()))
                    .collect::<Result<Vec<_>, String>>()?,
                None => sources.iter().filter_map(|source| self.step_details.get(*source))
                    .flat_map(|details| &details.needs).flat_map(now)
                    .filter(|need| need != id).collect(),
            };
            needs.sort();
            needs.dedup();
            let blocked = (row.status == StepStatus::Pending)
                .then(|| self.step_details.get(id)?.blocked.clone()).flatten();
            let details = StepDetails { parent, needs, blocked };
            if details != StepDetails::default() {
                related.insert(id.clone(), details);
            }
        }
        // Work that starts shows that the steps it is a part of can go on.
        for (row, id) in rows.iter().zip(&ids) {
            let mut next = (row.status == StepStatus::InProgress).then(|| id.clone());
            for _ in 0..ids.len() {
                let Some(details) = next.as_ref().and_then(|id| related.get_mut(id)) else { break };
                details.blocked = None;
                next = details.parent.clone();
            }
        }
        related.retain(|_, details| *details != StepDetails::default());
        self.step_details = related;
        let items = rows.iter()
            .map(|row| PlanItemArg { step: row.step.clone(), status: row.status })
            .collect::<Vec<_>>();
        let deadlocked = StepGraph::new(self, &items).map(|graph| graph.deadlocked()).unwrap_or_default();
        if !deadlocked.is_empty() {
            return Err(format!("steps {} {WAIT_FOR_EACH_OTHER}", quoted_rows(&items, deadlocked)));
        }
        Ok(())
    }

    /// The open parts of the named steps that the next checklist does not keep.
    /// Work that the user withdraws goes with all of its open sub-steps.
    pub(super) fn open_sub_steps(&self, named: &[String], rows: &[PlanItemArg], kept: &[PlanStepArg]) -> Vec<String> {
        let Some(graph) = StepGraph::new(self, rows) else { return Vec::new() };
        (0..rows.len())
            .filter(|row| {
                rows[*row].status != StepStatus::Completed
                    && !named.contains(&graph.ids[*row])
                    && graph.above(*row).any(|above| named.contains(&graph.ids[above]))
                    && !kept.iter().any(|kept| {
                        kept.step == rows[*row].step || kept.continues.contains(&graph.ids[*row])
                    })
            })
            .map(|row| graph.ids[row].clone())
            .collect()
    }
}

/// Bring the rows in line with their relations: a step with sub-steps follows them, starting it starts
/// the first one that can go on, and no step starts or finishes before what it needs.
pub(super) fn settle_steps(
    previous: Option<(&PlanLineage, &UpdatePlanArgs)>,
    lineage: &mut Arc<PlanLineage>,
    next: &mut UpdatePlanArgs,
) -> Result<(), String> {
    let rows = next.plan.as_mut_slice();
    let Some(graph) = StepGraph::new(lineage, rows) else { return Ok(()) };
    let earlier = previous.into_iter()
        .flat_map(|(lineage, plan)| plan.plan.iter().map(|row| (lineage.step_id(&row.step), row.status)))
        .collect::<HashMap<_, _>>();
    let was = |row: usize| earlier.get(&graph.ids[row]).copied();
    let submitted = rows.iter().map(|row| row.status).collect::<Vec<_>>();
    // The deepest first, so that a phase sees what its parts have started.
    let mut parents = (0..rows.len()).filter(|row| graph.is_parent(*row)).collect::<Vec<_>>();
    parents.sort_by_key(|row| std::cmp::Reverse(graph.above(*row).count()));
    for row in parents.iter().copied() {
        if graph.blocked[row].is_some() {
            for leaf in graph.leaves_below(row) {
                if rows[leaf].status == StepStatus::InProgress {
                    rows[leaf].status = StepStatus::Pending;
                }
            }
        }
        match rows[row].status {
            StepStatus::InProgress => {
                rows[row].status = StepStatus::Pending;
                if graph.leaves_below(row).any(|leaf| rows[leaf].status == StepStatus::InProgress) {
                    continue;
                }
                if let Some(leaf) = graph.leaves_below(row).find(|leaf| graph.can_go_on(*leaf, rows)) {
                    rows[leaf].status = StepStatus::InProgress;
                } else if was(row) != Some(StepStatus::InProgress) {
                    return Err(format!("step {} {NOTHING_TO_START}", quoted_rows(rows, [row])));
                }
            }
            StepStatus::Completed if was(row) != Some(StepStatus::Completed) => {
                let open = graph.leaves_below(row)
                    .filter(|leaf| rows[*leaf].status != StepStatus::Completed).collect::<Vec<_>>();
                if !open.is_empty() {
                    return Err(format!(
                        "step {} still has open sub-steps: {}. {OPEN_SUB_STEPS}",
                        quoted_rows(rows, [row]), quoted_rows(rows, open),
                    ));
                }
            }
            StepStatus::Pending | StepStatus::Completed => {}
        }
    }
    for row in parents {
        let completed = graph.children[row].iter().all(|child| rows[*child].status == StepStatus::Completed);
        // Completing the last part closes a step. Naming only its finished parts does not.
        let new_part = |child: &usize| {
            previous.and_then(|(lineage, _)| lineage.step_details.get(&graph.ids[*child])?.parent.as_ref())
                != Some(&graph.ids[row])
        };
        if completed && submitted[row] != StepStatus::Completed && graph.children[row].iter().any(new_part) {
            return Err(format!("step {} {ALL_PARTS_COMPLETED}", quoted_rows(rows, [row])));
        }
        rows[row].status = if completed { StepStatus::Completed } else { StepStatus::Pending };
    }
    for row in 0..rows.len() {
        if graph.is_parent(row) || rows[row].status == StepStatus::Pending || was(row) == Some(rows[row].status) {
            continue;
        }
        let unmet = graph.unmet(row, rows);
        if !unmet.is_empty() {
            return Err(format!(
                "step {} waits for {}. {REORDER_HELP}", quoted_rows(rows, [row]), quoted_rows(rows, unmet),
            ));
        }
    }
    let lifted = (0..rows.len())
        .filter(|row| rows[*row].status == StepStatus::Completed && graph.blocked[*row].is_some())
        .map(|row| graph.ids[row].clone())
        .collect::<Vec<_>>();
    drop(graph);
    for id in lifted {
        Arc::make_mut(lineage).set_block(&id, None, /*starts*/ false);
    }
    Ok(())
}
