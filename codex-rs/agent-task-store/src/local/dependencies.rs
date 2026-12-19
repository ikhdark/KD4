//! Validate dependency admissions and their transitive authority in one snapshot.
use super::*;
use crate::DependencyState;
use crate::RelationKind;

#[derive(Default)]
struct DependencyGraphCache {
    adjacency: HashMap<AssignmentId, Vec<AssignmentId>>,
    acyclic_subtrees: HashSet<AssignmentId>,
}

type DependencyReceipt = (Attempt, Option<(AgentReceipt, String)>);

/// Rows of ONE validation operation that only reads inside a single
/// transaction: each row of that snapshot is loaded at most once. The operation
/// creates it and drops it; it is never carried into a retry, a later
/// observation or another transaction. Source files are hashed every time.
#[derive(Default)]
pub(super) struct DependencyObservation {
    assignments: HashMap<AssignmentId, Arc<Assignment>>,
    bound_repositories: HashMap<AssignmentId, Option<String>>,
    receipts: HashMap<AssignmentId, Arc<DependencyReceipt>>,
    gates: HashMap<AssignmentId, Arc<DependencyGates>>,
    pub(super) sources: source_inspection::SourceObservation,
}

/// Gates admitted with a dependency, and those that keep it from being cleared.
type DependencyGates = (Vec<AgentGate>, Vec<(GateKind, GateStatus)>);

async fn dependency_reaches_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    start: AssignmentId,
    target: AssignmentId,
    cache: &mut DependencyGraphCache,
) -> StoreResult<bool> {
    // For top-level checks the target is fixed. For all subsequent checks the
    // edge from target to start already exists; an acyclic subtree cannot
    // return to that parent. Keep the cache within this database snapshot.
    let mut pending = vec![(start, false)];
    let mut seen = HashSet::new();
    let mut active = HashSet::new();
    let mut cyclic = false;
    while let Some((next, exiting)) = pending.pop() {
        if exiting {
            active.remove(&next);
            continue;
        }
        if cache.acyclic_subtrees.contains(&next) {
            continue;
        }
        if !seen.insert(next) {
            cyclic |= active.contains(&next);
            continue;
        }
        active.insert(next);
        let dependencies = match cache.adjacency.entry(next) {
            hash_map::Entry::Occupied(entry) => entry.into_mut(),
            hash_map::Entry::Vacant(entry) => {
                let json = sqlx::query_scalar::<_, String>(
                    "SELECT body_json FROM assignments WHERE assignment_id = ?",
                )
                .bind(next.to_string())
                .fetch_optional(&mut **transaction)
                .await?;
                let dependencies = match json {
                    Some(json) => decode_assignment(&json)?.dependencies,
                    None => Vec::new(),
                };
                entry.insert(dependencies)
            }
        };
        if dependencies.contains(&target) {
            return Ok(true);
        }
        pending.push((next, true));
        pending.extend(dependencies.iter().map(|child| (*child, false)));
    }
    if !cyclic {
        cache.acyclic_subtrees.extend(seen);
    }
    Ok(false)
}

pub(super) async fn validate_dependencies_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    candidate_id: AssignmentId,
    repository_id: Option<&str>,
    dependencies: &[AssignmentId],
    judged_targets: &[AssignmentId],
    observes_live_source: &mut bool,
) -> StoreResult<Vec<crate::DependencyAdmission>> {
    validate_dependencies_observed_tx(
        transaction, candidate_id, repository_id, dependencies, judged_targets,
        observes_live_source, &mut DependencyObservation::default(),
    ).await
}

/// `observation` belongs to the caller's one read-only operation in `transaction`.
async fn validate_dependencies_observed_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    candidate_id: AssignmentId,
    repository_id: Option<&str>,
    dependencies: &[AssignmentId],
    judged_targets: &[AssignmentId],
    observes_live_source: &mut bool,
    observation: &mut DependencyObservation,
) -> StoreResult<Vec<crate::DependencyAdmission>> {
    let mut graph = DependencyGraphCache::default();
    let admitted = validate_direct_dependencies_tx(
        transaction, candidate_id, repository_id, dependencies, judged_targets, &mut graph,
        observation, observes_live_source,
    ).await?;
    // Follow prerequisite provenance iteratively: a sealed intermediate result
    // cannot hide a superseded input. One database snapshot, no recursive tasks
    // or cross-transaction freshness cache; shared DAG nodes are visited once.
    // A judgment edge exposes the artifact, not acceptance of its inputs.
    let mut pending = dependencies.iter().copied()
        .filter(|dependency| !judged_targets.contains(dependency)).collect::<Vec<_>>();
    let mut visited = HashSet::new();
    while let Some(dependency_id) = pending.pop() {
        if !visited.insert(dependency_id) {
            continue;
        }
        let dependency = match observation.assignments.get(&dependency_id) {
            Some(dependency) => dependency.clone(),
            None => Arc::new(load_assignment_tx(transaction, dependency_id).await?),
        };
        let judged_targets = judged_dependency_targets(&dependency);
        let current = validate_direct_dependencies_tx(
            transaction, dependency_id, Some(&dependency.repository_id), &dependency.dependencies,
            judged_targets, &mut graph,
            observation, observes_live_source,
        ).await?;
        let captured = load_dependency_admissions_tx(transaction, dependency_id).await?;
        let blockers = compare_dependency_admissions(&dependency.dependencies, &captured, &current);
        if !blockers.is_empty() {
            return Err(StoreError::DependencyBlocked { blockers });
        }
        pending.extend(dependency.dependencies.iter().copied()
            .filter(|dependency_id| !judged_targets.contains(dependency_id)));
    }
    Ok(admitted)
}

pub(super) async fn load_dependency_admissions_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<Vec<crate::DependencyAdmission>> {
    sqlx::query_scalar::<_, String>(
        "SELECT body_json FROM dependency_admissions WHERE assignment_id = ? ORDER BY dependency_id",
    ).bind(assignment_id.to_string()).fetch_all(&mut **transaction).await?
        .into_iter().map(|body| decode(&body)).collect()
}

fn compare_dependency_admissions(
    dependencies: &[AssignmentId],
    captured: &[crate::DependencyAdmission],
    current: &[crate::DependencyAdmission],
) -> Vec<DependencyBlocker> {
    dependencies.iter().filter_map(|dependency_id| {
        let pin = captured.iter().find(|pin| pin.assignment_id == *dependency_id);
        let authority = current.iter().find(|authority| authority.assignment_id == *dependency_id);
        match (pin, authority) {
            (Some(pin), Some(authority))
                if pin.attempt_id == authority.attempt_id
                    && pin.receipt_sha256 == authority.receipt_sha256 => None,
            (Some(_), Some(_)) => Some(DependencyBlocker {
                assignment_id: *dependency_id,
                state: DependencyState::Blocked,
                detail: "dependency attempt or sealed receipt changed since admission; create a replacement assignment against current prerequisites".into(),
            }),
            _ => Some(DependencyBlocker {
                assignment_id: *dependency_id,
                state: DependencyState::Unknown,
                detail: "dependency admission provenance or current authority is unavailable".into(),
            }),
        }
    }).collect()
}

pub(super) fn judged_dependency_targets(assignment: &Assignment) -> &[AssignmentId] {
    assignment.relation.as_ref().filter(|relation| matches!(
        (assignment.assignment_kind, relation.kind),
        (AssignmentKind::Review, RelationKind::Review)
    )).map(|relation| relation.target_assignment_ids.as_slice()).unwrap_or_default()
}

pub(super) async fn dependency_authority_blockers_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    captured: &[crate::DependencyAdmission],
) -> StoreResult<Vec<DependencyBlocker>> {
    observe_dependency_authority_tx(transaction, assignment, captured, &mut false).await
}

pub(super) async fn observe_dependency_authority_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    captured: &[crate::DependencyAdmission],
    observes_live_source: &mut bool,
) -> StoreResult<Vec<DependencyBlocker>> {
    observe_dependency_authority_observed_tx(
        transaction, assignment, captured, observes_live_source,
        &mut DependencyObservation::default(),
    ).await
}

/// `observation` belongs to the caller's one read-only operation in `transaction`.
pub(super) async fn observe_dependency_authority_observed_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    captured: &[crate::DependencyAdmission],
    observes_live_source: &mut bool,
    observation: &mut DependencyObservation,
) -> StoreResult<Vec<DependencyBlocker>> {
    // A review target is an immutable object being judged, not
    // an accepted input. Its own negative verdict must not prevent the judge
    // from sealing a report. A new target attempt still invalidates that pin.
    let judged_targets = judged_dependency_targets(assignment);
    let prerequisites = assignment.dependencies.iter().copied()
        .filter(|dependency| !judged_targets.contains(dependency)).collect::<Vec<_>>();
    match validate_dependencies_observed_tx(
        transaction, assignment.assignment_id, Some(&assignment.repository_id), &prerequisites, &[],
        observes_live_source, observation,
    ).await {
        Ok(mut current) => {
            let mut blockers = Vec::new();
            for target_id in judged_targets {
                let target = load_current_attempt_tx(transaction, *target_id).await?;
                if let Some((receipt, body)) = load_receipt_tx(transaction, &target).await? {
                    current.push(crate::DependencyAdmission {
                        assignment_id: *target_id,
                        attempt_id: receipt.attempt_id,
                        receipt_sha256: hash_bytes(body.as_bytes()),
                        gates: Vec::new(),
                    });
                } else {
                    blockers.push(DependencyBlocker {
                        assignment_id: *target_id,
                        state: DependencyState::Incomplete,
                        detail: "review target has no current sealed receipt".into(),
                    });
                }
            }
            blockers.extend(compare_dependency_admissions(&assignment.dependencies, captured, &current));
            Ok(blockers)
        }
        Err(StoreError::DependencyBlocked { blockers }) => Ok(blockers),
        Err(error) => Err(error),
    }
}

#[allow(clippy::too_many_arguments)]
async fn validate_direct_dependencies_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    candidate_id: AssignmentId,
    repository_id: Option<&str>,
    dependencies: &[AssignmentId],
    judged_targets: &[AssignmentId],
    graph: &mut DependencyGraphCache,
    observation: &mut DependencyObservation,
    observes_live_source: &mut bool,
) -> StoreResult<Vec<crate::DependencyAdmission>> {
    let mut blockers = Vec::new();
    let mut admitted = Vec::new();
    for dependency in dependencies {
        if *dependency == candidate_id {
            blockers.push(DependencyBlocker {
                assignment_id: *dependency,
                state: DependencyState::SelfReference,
                detail: "an assignment cannot depend on itself".to_string(),
            });
            continue;
        }
        let known = observation.assignments.get(dependency).cloned();
        let exists = known.is_some() || sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM assignments WHERE assignment_id = ?",
        )
        .bind(dependency.to_string())
        .fetch_one(&mut **transaction)
        .await?
            != 0;
        if !exists {
            blockers.push(DependencyBlocker {
                assignment_id: *dependency,
                state: DependencyState::Unknown,
                detail: "dependency does not exist".to_string(),
            });
            continue;
        }
        let dependency_assignment = match known {
            Some(assignment) => assignment,
            None => {
                let assignment = Arc::new(load_assignment_tx(transaction, *dependency).await?);
                observation.assignments.insert(*dependency, assignment.clone());
                assignment
            }
        };
        graph.adjacency.entry(*dependency)
            .or_insert_with(|| dependency_assignment.dependencies.clone());
        if let Some(repository_id) = repository_id {
            let bound_repository_id = match observation.bound_repositories.get(dependency) {
                Some(bound) => bound.clone(),
                None => {
                    let bound = sqlx::query_scalar::<_, String>(
                        "SELECT repository_id FROM assignment_repositories WHERE assignment_id = ?",
                    )
                    .bind(dependency.to_string())
                    .fetch_optional(&mut **transaction)
                    .await?;
                    observation.bound_repositories.insert(*dependency, bound.clone());
                    bound
                }
            };
            if bound_repository_id.as_deref() != Some(repository_id)
                || dependency_assignment.repository_id != repository_id
            {
                blockers.push(DependencyBlocker {
                    assignment_id: *dependency,
                    state: DependencyState::Unknown,
                    detail: "dependency belongs to a different or legacy-unbound repository"
                        .to_string(),
                });
                continue;
            }
        }
        if dependency_reaches_tx(transaction, *dependency, candidate_id, graph).await? {
            blockers.push(DependencyBlocker {
                assignment_id: *dependency,
                state: DependencyState::Cyclic,
                detail: "dependency would create a cycle".to_string(),
            });
            continue;
        }
        let sealed = match observation.receipts.get(dependency) {
            Some(sealed) => sealed.clone(),
            None => {
                let attempt = load_current_attempt_tx(transaction, *dependency).await?;
                let receipt = load_receipt_tx(transaction, &attempt).await?;
                let sealed = Arc::new((attempt, receipt));
                observation.receipts.insert(*dependency, sealed.clone());
                sealed
            }
        };
        let (dependency_attempt, Some((receipt, receipt_json))) = (&sealed.0, &sealed.1) else {
            blockers.push(DependencyBlocker {
                assignment_id: *dependency,
                state: DependencyState::Incomplete,
                detail: "dependency has no sealed receipt".to_string(),
            });
            continue;
        };
        if judged_targets.contains(dependency) {
            admitted.push(crate::DependencyAdmission {
                assignment_id: *dependency,
                attempt_id: receipt.attempt_id,
                receipt_sha256: hash_bytes(receipt_json.as_bytes()),
                gates: Vec::new(),
            });
            continue;
        }
        if dependency_attempt.state == AttemptState::NeedsMain
            || gates::has_negative_verdict_tx(transaction, dependency_attempt.attempt_id).await?
        {
            blockers.push(DependencyBlocker {
                assignment_id: *dependency,
                state: DependencyState::Blocked,
                detail: "dependency requires main intervention".to_string(),
            });
            continue;
        }
        if !receipt.status.is_success() {
            blockers.push(DependencyBlocker {
                assignment_id: *dependency,
                state: dependency_state(receipt.status),
                detail: format!("dependency receipt is {:?}", receipt.status),
            });
            continue;
        }
        if !receipt.completes_current_contract(&dependency_assignment, dependency_attempt) {
            blockers.push(DependencyBlocker {
                assignment_id: *dependency,
                state: DependencyState::Blocked,
                detail: "dependency receipt does not complete the preserved current contract".into(),
            });
            continue;
        }
        let (assessments, observed) = source_inspection::assess_observed_tx(
            transaction, &dependency_assignment, dependency_attempt,
            &receipt.criterion_results, &receipt.validation_call_ids, false,
            &mut observation.sources,
        ).await?;
        *observes_live_source |= observed;
        if let Some(assessment) = assessments.iter().find(|assessment| !assessment.satisfied) {
            blockers.push(DependencyBlocker {
                assignment_id: *dependency, state: DependencyState::Blocked,
                detail: format!("{}: {}", assessment.criterion_id, assessment.reason),
            });
            continue;
        }
        let gates = match observation.gates.get(dependency) {
            Some(gates) => gates.clone(),
            None => {
                let gates = Arc::new(
                    load_dependency_gates_tx(transaction, *dependency, dependency_attempt.attempt_id).await?,
                );
                observation.gates.insert(*dependency, gates.clone());
                gates
            }
        };
        let (accepted_gates, blocking_gates) = &*gates;
        admitted.push(crate::DependencyAdmission {
            assignment_id: *dependency,
            attempt_id: receipt.attempt_id,
            receipt_sha256: hash_bytes(receipt_json.as_bytes()),
            gates: accepted_gates.clone(),
        });
        if !blocking_gates.is_empty() {
            let state = if blocking_gates
                .iter()
                .all(|(_, status)| *status == GateStatus::Pending)
            {
                DependencyState::Incomplete
            } else {
                DependencyState::Blocked
            };
            let detail = blocking_gates
                .iter()
                .map(|(kind, status)| format!("{kind:?}={status:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            blockers.push(DependencyBlocker {
                assignment_id: *dependency,
                state,
                detail: format!("dependency gates are not cleared: {detail}"),
            });
        }
    }
    if blockers.is_empty() {
        Ok(admitted)
    } else {
        Err(StoreError::DependencyBlocked { blockers })
    }
}

async fn load_dependency_gates_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    dependency: AssignmentId,
    attempt_id: AttemptId,
) -> StoreResult<DependencyGates> {
    let gate_rows =
        sqlx::query("SELECT body_json FROM gates WHERE assignment_id = ? ORDER BY kind")
            .bind(dependency.to_string())
            .fetch_all(&mut **transaction)
            .await?;
    let mut blocking_gates = Vec::new();
    let mut accepted_gates = Vec::new();
    for row in gate_rows {
        let gate: AgentGate = decode(row.get::<String, _>("body_json").as_str())?;
        if gate.assignment_id != dependency {
            return Err(StoreError::CorruptData(format!(
                "gate identity does not match dependency {dependency}"
            )));
        }
        if matches!(gate.kind, GateKind::Review | GateKind::Verification) {
            // Pending review remains deliberately speculative. Only an
            // explicit verdict bound to the current attempt fences it.
            if gates::requires_main(&gate) {
                let verdict = sqlx::query_scalar::<_, String>(
                    "SELECT body_json FROM gate_verdicts WHERE attempt_id = ? AND kind = ?",
                ).bind(attempt_id.to_string()).bind(encode(&gate.kind)?)
                    .fetch_optional(&mut **transaction).await?;
                if verdict.as_deref().map(decode::<AgentGate>).transpose()?.as_ref() == Some(&gate) {
                    blocking_gates.push((gate.kind, gate.status));
                }
            }
            continue;
        }
        if !matches!(gate.status, GateStatus::Passed | GateStatus::Waived)
        {
            blocking_gates.push((gate.kind, gate.status));
        }
        accepted_gates.push(gate);
    }
    Ok((accepted_gates, blocking_gates))
}

fn dependency_state(status: AgentStatusClaim) -> DependencyState {
    match status {
        AgentStatusClaim::Blocked | AgentStatusClaim::NeedsMain => DependencyState::Blocked,
        AgentStatusClaim::Failed => DependencyState::Failed,
        AgentStatusClaim::Violated => DependencyState::Violated,
        AgentStatusClaim::Abandoned => DependencyState::Abandoned,
        AgentStatusClaim::Completed => DependencyState::Incomplete,
    }
}
