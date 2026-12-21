use super::*;
use crate::environment_selection::TurnEnvironmentSnapshot;
use tracing::error;

pub(crate) async fn discover_project_instructions_with_markers(
    config: Arc<Config>,
    environments: &TurnEnvironmentSnapshot,
    project_root_markers: &[String],
) -> ProjectInstructionsDiscovery {
    if config.project_doc_max_bytes == 0 {
        return ProjectInstructionsDiscovery {
            workspace: None,
            complete: true,
        };
    }

    let complete = environments.starting().is_none();
    let workspace = if let Some(environment) = environments.primary() {
        let filesystem = environment.environment.get_filesystem();
        // Discover only applicable ancestors. Optional descendant inventories
        // must not spawn a repository walk at every sampling boundary.
        let result = agents_md_paths_with_markers(
            config.as_ref(),
            environment.native_cwd(),
            filesystem.as_ref(),
            project_root_markers,
        )
        .await;
        Some(EnvironmentProjectInstructionsDiscovery {
            environment_id: environment.environment_id.clone(),
            cwd: environment.cwd().clone(),
            filesystem,
            result,
        })
    } else {
        None
    };

    ProjectInstructionsDiscovery {
        workspace,
        complete,
    }
}

pub(crate) async fn load_project_instructions_with_fallback(
    config: &Config,
    user_instructions: Option<UserInstructions>,
    discovery: ProjectInstructionsDiscovery,
    omission_recovery: Option<&ProjectDocOmissionRecovery>,
    previous: Option<(&LoadedAgentsMd, &[RetainedProjectDoc])>,
) -> ProjectInstructionsLoad {
    let mut loaded = LoadedAgentsMd::from_user_instructions(user_instructions);
    let remaining_source_bytes = config.project_doc_max_bytes;
    let mut remaining_rendered_bytes = project_doc_rendered_max_bytes(config.project_doc_max_bytes);
    let aggregate_reserve =
        remaining_rendered_bytes.min(PROJECT_DOC_AGGREGATE_NOTICE_RESERVE_BYTES);
    remaining_rendered_bytes = remaining_rendered_bytes.saturating_sub(aggregate_reserve);
    let mut omitted_documents = Vec::new();
    let mut fallback_notice = None;
    let mut retained_sources = Vec::new();
    let mut complete = discovery.complete;
    if remaining_source_bytes == 0 {
        return ProjectInstructionsLoad {
            loaded: (!loaded.is_empty()).then_some(loaded),
            complete,
            retained_sources,
        };
    }

    if let Some(EnvironmentProjectInstructionsDiscovery {
        environment_id,
        cwd,
        filesystem,
        result,
    }) = discovery.workspace
    {
        let (candidates, retained) = match result {
            Ok(candidates) => (candidates, None),
            Err(err) => {
                complete = false;
                error!(target: "codex_core::agents_md",
                    environment_id,
                    "error trying to find AGENTS.md docs: {err:#}"
                );
                // Retained source bytes cannot reconstruct paths that were never admitted.
                // Preserve the same-scope notice, but only advertise a verified locator.
                if let Some((previous, _)) = previous
                    && let Some(mut entry) = previous.omission_notice().cloned()
                {
                    if previous.has_unverified_omission_receipt(None) {
                        let verified =
                            ProjectDocOmissionRecovery::verified_manifest_notice(omission_recovery)
                                .await;
                        if previous.has_unverified_omission_receipt(verified.as_deref()) {
                            entry.strip_omission_receipt();
                        }
                    }
                    fallback_notice = Some(entry);
                }
                let retained = retain_failed_environment(previous, &environment_id, &cwd);
                let candidates = retained.iter().map(|doc| doc.candidate.clone()).collect();
                (candidates, Some(retained))
            }
        };
        let generated_overhead = if loaded.user_instructions.is_some() {
            AGENTS_MD_SEPARATOR.len()
        } else {
            0
        };
        let omitted_candidate = |candidate: &ProjectDocCandidate| {
            ProjectDocOmission::new(&environment_id, &cwd, &candidate.path, candidate.size)
        };
        if generated_overhead >= remaining_rendered_bytes {
            omitted_documents.extend(candidates.iter().map(omitted_candidate));
        } else if !candidates.is_empty() {
            remaining_rendered_bytes -= generated_overhead;
            let source_order = candidates
                .iter()
                .enumerate()
                .map(|(index, candidate)| (candidate.path.clone(), index))
                .collect::<std::collections::HashMap<_, _>>();
            let mut project_docs = if let Some(retained) = retained {
                retained
            } else {
                let (project_docs, failed_sources, skipped) = read_discovered_project_docs(
                    filesystem.as_ref(),
                    &candidates,
                    remaining_source_bytes.min(remaining_rendered_bytes),
                    previous.map(|(_, sources)| (sources, environment_id.as_str(), &cwd)),
                ).await;
                complete &= failed_sources.is_empty();
                omitted_documents.extend(skipped.iter().map(omitted_candidate));
                project_docs
            };
            // Allocation uses actual retained prefixes, including fallback bodies
            // and UTF-8 boundary slack, rather than discovery metadata estimates.
            let mut remaining = remaining_source_bytes;
            for doc in project_docs.iter_mut().rev() {
                truncate_project_doc_to_budget(&mut doc.read, remaining);
                remaining = remaining.saturating_sub(doc.read.retained_data.len());
            }
            let environment_load = render_project_docs(
                &environment_id,
                &cwd,
                project_docs,
                remaining_rendered_bytes,
            );
            omitted_documents.extend(environment_load.omitted_documents);
            retained_sources = environment_load.retained_sources;
            let environment_start = loaded.entries.len();
            if let Some(docs) = environment_load.loaded {
                loaded.entries.extend(docs.entries);
            }
            loaded.entries[environment_start..].sort_by_key(|entry| match &entry.provenance {
                InstructionProvenance::Project { source_path, .. } => source_order
                    .get(source_path)
                    .copied()
                    .unwrap_or(usize::MAX),
                _ => usize::MAX,
            });
        }
    }

    if !omitted_documents.is_empty() {
        let notice = match omission_recovery {
            Some(owner) => owner.notice(config, &omitted_documents).await,
            None => aggregate_project_doc_omission_notice(&omitted_documents),
        };
        debug_assert!(
            ContextUserInstructions::escaped_text_len(&notice)
                .saturating_add(INSTRUCTION_ENTRY_SEPARATOR.len())
                <= aggregate_reserve
        );
        loaded.entries.push(InstructionEntry {
            contents: notice,
            provenance: InstructionProvenance::Internal,
        });
    } else if let Some(entry) = fallback_notice {
        loaded.entries.push(entry);
    }

    ProjectInstructionsLoad {
        loaded: (!loaded.is_empty()).then_some(loaded),
        complete,
        retained_sources,
    }
}

fn retained_source<'a>(
    sources: &'a [RetainedProjectDoc],
    environment_id: &str,
    cwd: &PathUri,
    path: &PathUri,
) -> Option<&'a RetainedProjectDoc> {
    sources.iter().find(|source| {
        source.environment_id == environment_id
            && &source.cwd == cwd
            && &source.candidate.path == path
    })
}

fn retain_failed_environment(
    previous: Option<(&LoadedAgentsMd, &[RetainedProjectDoc])>,
    environment_id: &str,
    cwd: &PathUri,
) -> Vec<LoadedProjectDoc> {
    // Freshness is reported by the existing world-state transition. Putting a
    // notice in the body would spuriously replace unchanged instructions.
    let Some((previous, sources)) = previous else {
        return Vec::new();
    };
    let mut retained = Vec::new();
    for entry in &previous.entries {
        let InstructionProvenance::Project {
            source_path,
            environment_id: id,
            cwd: old_cwd,
        } = &entry.provenance
        else {
            continue;
        };
        if id != environment_id || old_cwd != cwd {
            continue;
        }
        if let Some(source) = retained_source(sources, environment_id, cwd, source_path) {
            retained.push(LoadedProjectDoc {
                candidate: ProjectDocCandidate {
                    path: source.candidate.path.clone(),
                    size: source.read.original_bytes,
                },
                read: source.read.clone(),
            });
        }
    }
    retained
}

async fn read_discovered_project_docs<'a>(
    fs: &dyn ExecutorFileSystem,
    paths: &'a [ProjectDocCandidate],
    max_total: usize,
    fallback: Option<(&[RetainedProjectDoc], &str, &PathUri)>,
) -> (Vec<LoadedProjectDoc>, Vec<PathUri>, &'a [ProjectDocCandidate]) {
    const BODY_READ_WINDOW: usize = 2;

    let remaining = std::sync::atomic::AtomicUsize::new(max_total);
    let mut project_docs = Vec::new();
    let mut failed_sources = Vec::new();
    let mut admitted = 0;
    // Keep just one speculative body beyond the nearest pending candidate.
    // Deduct actual bytes, never the potentially stale discovery sizes.
    let mut reads = futures::stream::iter(paths.iter().rev().cloned())
        .map(|candidate| {
            let remaining = remaining.load(std::sync::atomic::Ordering::Relaxed);
            async move {
                let read = read_project_doc(fs, &candidate, remaining).await;
                (candidate, read)
            }
        })
        .buffered(BODY_READ_WINDOW);
    while remaining.load(std::sync::atomic::Ordering::Relaxed) > 0 {
        let Some((candidate, read)) = reads.next().await else { break };
        admitted += 1;
        let mut project_doc = match read {
            Ok(Some(read)) => read,
            Ok(None) => continue,
            Err(err) => {
                error!(target: "codex_core::agents_md", path = %candidate.path, "error reading instruction source: {err:#}");
                failed_sources.push(candidate.path.clone());
                let cached = fallback.and_then(|(previous, environment_id, cwd)| {
                    retained_source(previous, environment_id, cwd, &candidate.path)
                });
                let Some(cached) = cached else {
                    continue;
                };
                // Admit the last accepted body at its normal nearest-first priority,
                // before fresh ancestors consume the shared budget. No extra I/O.
                cached.read.clone()
            }
        };

        if let Some(valid_up_to) = project_doc.utf8_boundary_truncation {
            project_doc.retained_data.truncate(valid_up_to);
        }
        let allowance = remaining.load(std::sync::atomic::Ordering::Relaxed);
        truncate_project_doc_to_budget(&mut project_doc, allowance);
        let retained_bytes = project_doc.retained_data.len();
        project_docs.push(LoadedProjectDoc {
            candidate,
            read: project_doc,
        });
        remaining.store(allowance.saturating_sub(retained_bytes), std::sync::atomic::Ordering::Relaxed);
    }
    // Dropping this stream cancels lookahead without reordering any accepted
    // document. The unadmitted candidates still have discovery metadata.
    drop(reads);
    project_docs.reverse();
    (project_docs, failed_sources, &paths[..paths.len() - admitted])
}
