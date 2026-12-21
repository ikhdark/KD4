use super::*;
use codex_apply_patch::AppliedPatchChange;
use codex_apply_patch::AppliedPatchDelta;
use codex_apply_patch::AppliedPatchFileChange;

impl TurnDiffTracker {
    pub(crate) fn track_delta_for_call(
        &mut self,
        environment_id: &str,
        delta: &AppliedPatchDelta,
        call_id: Option<&str>,
        agent_id: Option<&str>,
        workspace_bridges: &[crate::tools::handlers::workspace::Bridge],
    ) {
        for original in delta.changes() {
            let change = delta.endpoint_change(original);
            self.observed_patch_paths.insert(change.path.clone());
            if let AppliedPatchFileChange::Update { move_path: Some(path), .. } = &change.change {
                self.observed_patch_paths.insert(path.clone());
            }
        }
        self.retain_owned_operation(environment_id, delta, call_id, agent_id);
        if !delta.is_empty() {
            self.observed_patch_mutation = true;
            self.record_mutation();
        } else if !delta.is_exact() {
            self.mutation_revision = self.mutation_revision.saturating_add(1);
        }

        if !self.valid {
            // The exact diff is gone, but changed-path consumers (completion
            // attribution, live-session publication) still need this edit.
            self.record_unavailable_delta_paths(environment_id, delta);
            return;
        }

        if !delta.is_exact() {
            self.record_invalidation_cause(serde_json::json!({
                "tool": "apply_patch", "mutation_class": "inexact_patch_delta",
                "environment_id": environment_id, "call_id": call_id,
            }));
            self.record_unavailable_delta_paths(environment_id, delta);
            self.invalidate();
            return;
        }

        self.set_patch_modes(environment_id, delta.preimage_modes().clone());

        let mut changed = HashSet::new();
        for original in delta.changes() {
            let change = delta.endpoint_change(original);
            let spelling = TrackedPath::new(environment_id, &original.path);
            let endpoint = TrackedPath::new(environment_id, &change.path);
            // Check against previously observed endpoints before registering
            // this operation, including known absence after add/delete cycles.
            let continuous = self.patch_preimages_match(environment_id, &change);
            // A proven sibling bridge explains the gap, but never makes those
            // bytes ours. Exclude the path from the owned diff as before.
            let bridge = if !continuous && environment_id == "local" {
                let proof = self.patch_preimage_fingerprints(environment_id, &change);
                workspace_bridges.iter().find(|(path,pre,post,_)|
                    path == &change.path && proof.as_array().is_some_and(|a|a.len()==1)
                    && proof[0]["expected_sha256"].as_str()==Some(pre.as_str())
                    && proof[0]["observed_sha256"].as_str()==Some(post.as_str()))
                    .map(|(_,_,_,owners)|owners.clone())
            } else { None };
            self.native_patch_paths
                .insert(endpoint.clone(), change.path_uri().to_abs_path().ok());
            if let AppliedPatchFileChange::Update {
                move_path: Some(path),
                ..
            } = &change.change
            {
                self.native_patch_paths.insert(
                    TrackedPath::new(environment_id, path),
                    change.move_path_uri().and_then(|uri| uri.to_abs_path().ok()),
                );
            }
            if let Some(previous) = self.endpoint_by_spelling.insert(spelling.clone(), endpoint.clone())
                && previous != endpoint
            {
                let mut previous_partners = HashSet::new();
                self.collect_diff_partners(&previous, &mut previous_partners);
                changed.extend(previous_partners.iter().cloned());
                self.unavailable_paths.extend(previous_partners);
                self.unavailable_paths.insert(endpoint.clone());
                self.record_invalidation_cause(serde_json::json!({
                    "tool": "apply_patch", "mutation_class": "patch_endpoint_retargeted",
                    "environment_id": environment_id, "call_id": call_id,
                    "paths": [self.display_path(&previous), self.display_path(&endpoint)],
                }));
                self.unattributed_paths.extend([previous, endpoint.clone()]);
            }
            if let Some(mode) = self.patch_modes.remove(&spelling) {
                self.patch_modes.insert(endpoint, mode);
            }
            let change = &change;
            let mut paths = vec![TrackedPath::new(environment_id, &change.path)];
            if let AppliedPatchFileChange::Update {
                move_path: Some(path),
                ..
            } = &change.change
            {
                paths.push(TrackedPath::new(environment_id, path));
            }
            // An earlier recorded effect that made these paths unavailable left
            // stale expected content and recorded its own attribution (declared
            // command paths stay owned). Do not relabel them as another writer's.
            let already_unavailable = paths
                .iter()
                .all(|path| self.unavailable_paths.contains(path));
            let mut partners = HashSet::new();
            for path in &paths {
                self.collect_diff_partners(path, &mut changed);
                self.collect_diff_partners(path, &mut partners);
            }
            if !continuous
                || partners
                    .iter()
                    .any(|path| self.unavailable_paths.contains(path))
            {
                self.unavailable_paths.extend(partners);
                if let Some(owners) = bridge {
                    self.record_invalidation_cause(serde_json::json!({
                        "tool":"apply_patch","mutation_class":"workspace_ledger_bridge",
                        "call_id":call_id,"sessions_newest_first":owners,"path":change.path,
                    }));
                } else if !continuous && !already_unavailable {
                    self.unattributed_paths.extend(paths.iter().cloned());
                    self.record_invalidation_cause(serde_json::json!({
                        "tool": "apply_patch", "mutation_class": "patch_preimage_discontinuity",
                        "environment_id": environment_id, "call_id": call_id,
                        "paths": paths.iter().map(|path| self.display_path(path)).collect::<Vec<_>>(),
                        "preimages": self.patch_preimage_fingerprints(environment_id, change),
                    }));
                }
            }
            self.edit_audit.observe(
                self.next_owned_operation,
                &paths,
                &change.change,
                continuous && !paths.iter().any(|path| self.unavailable_paths.contains(path)),
            );
            self.apply_change(environment_id, change);
            for path in &paths {
                self.collect_diff_partners(path, &mut changed);
            }
        }
        self.refresh_unified_diff(changed);
        self.patch_modes.clear();
    }

    /// Keeps the known endpoints of a patch that cannot join the exact diff,
    /// so unavailable paths still qualify later diff recovery. Nothing is rendered.
    fn record_unavailable_delta_paths(&mut self, environment_id: &str, delta: &AppliedPatchDelta) {
        for original in delta.changes() {
            let change = delta.endpoint_change(original);
            self.unavailable_paths
                .insert(TrackedPath::new(environment_id, &change.path));
            if let AppliedPatchFileChange::Update {
                move_path: Some(path),
                ..
            } = &change.change
            {
                self.unavailable_paths
                    .insert(TrackedPath::new(environment_id, path));
            }
        }
    }

    fn set_patch_modes(
        &mut self,
        environment_id: &str,
        modes: HashMap<PathBuf, String>,
    ) {
        self.patch_modes = modes
            .into_iter()
            .map(|(path, mode)| (TrackedPath::new(environment_id, &path), mode))
            .collect();
    }

    fn remove_origin(&mut self, path: &TrackedPath) -> Option<TrackedPath> {
        let origin = self.origin_by_current_path.remove(path)?;
        self.destination_by_origin.remove(&origin);
        Some(origin)
    }

    fn patch_preimage_fingerprints(
        &self,
        environment_id: &str,
        change: &AppliedPatchChange,
    ) -> serde_json::Value {
        use sha2::Digest;
        let describe = |path: &Path, incoming: Option<&str>| {
            let tracked = TrackedPath::new(environment_id, path);
            let expected = self
                .current_by_path
                .get(&tracked)
                .map(|value| value.content.as_str());
            let hash = |value: Option<&str>| {
                value.map(|text| hex::encode(sha2::Sha256::digest(text.as_bytes())))
            };
            serde_json::json!({
                "path": self.display_path(&tracked),
                "expected_sha256": hash(expected), "observed_sha256": hash(incoming),
            })
        };
        match &change.change {
            AppliedPatchFileChange::Add {
                overwritten_content,
                ..
            } => serde_json::json!([describe(&change.path, overwritten_content.as_deref())]),
            AppliedPatchFileChange::Delete { content } => {
                serde_json::json!([describe(&change.path, Some(content))])
            }
            AppliedPatchFileChange::Update {
                old_content,
                move_path,
                overwritten_move_content,
                ..
            } => {
                let mut paths = vec![describe(&change.path, Some(old_content))];
                if let Some(destination) = move_path {
                    paths.push(describe(destination, overwritten_move_content.as_deref()));
                }
                serde_json::Value::Array(paths)
            }
        }
    }

    fn patch_preimages_match(&self, environment_id: &str, change: &AppliedPatchChange) -> bool {
        let matches = |path: &Path, incoming: Option<&str>| {
            let path = TrackedPath::new(environment_id, path);
            // Endpoint metadata outlives a net-zero owned add/delete cycle.
            let known = self.native_patch_paths.contains_key(&path)
                || self.baseline_by_path.contains_key(&path)
                || self.current_by_path.contains_key(&path);
            !known
                || self
                    .current_by_path
                    .get(&path)
                    .map(|value| value.content.as_str())
                    == incoming
        };
        match &change.change {
            AppliedPatchFileChange::Add {
                overwritten_content,
                ..
            } => matches(&change.path, overwritten_content.as_deref()),
            AppliedPatchFileChange::Delete { content } => matches(&change.path, Some(content)),
            AppliedPatchFileChange::Update {
                old_content,
                move_path,
                overwritten_move_content,
                ..
            } => {
                matches(&change.path, Some(old_content))
                    && move_path
                        .as_ref()
                        .is_none_or(|path| matches(path, overwritten_move_content.as_deref()))
            }
        }
    }

    fn apply_change(&mut self, environment_id: &str, change: &AppliedPatchChange) {
        let source_path = TrackedPath::new(environment_id, change.path.as_path());
        match &change.change {
            AppliedPatchFileChange::Add {
                content,
                overwritten_content,
            } => self.apply_add(source_path, content, overwritten_content.as_deref()),
            AppliedPatchFileChange::Delete { content } => self.apply_delete(source_path, content),
            AppliedPatchFileChange::Update {
                move_path,
                old_content,
                overwritten_move_content,
                new_content,
            } => {
                let move_path = move_path
                    .as_deref()
                    .map(|path| TrackedPath::new(environment_id, path));
                self.apply_update(
                    source_path,
                    move_path,
                    old_content,
                    overwritten_move_content.as_deref(),
                    new_content,
                )
            }
        }
    }

    fn apply_add(&mut self, path: TrackedPath, content: &str, overwritten_content: Option<&str>) {
        self.remove_origin(&path);
        if !self.current_by_path.contains_key(&path)
            && !self.baseline_by_path.contains_key(&path)
            && let Some(overwritten_content) = overwritten_content
        {
            let overwritten_content = self.tracked_content(&path, overwritten_content);
            self.baseline_by_path
                .insert(path.clone(), overwritten_content);
        }
        let content = self.tracked_content(&path, content);
        self.current_by_path.insert(path, content);
    }

    fn apply_delete(&mut self, path: TrackedPath, content: &str) {
        if self.current_by_path.remove(&path).is_none()
            && !self.baseline_by_path.contains_key(&path)
        {
            let content = self.tracked_content(&path, content);
            self.baseline_by_path.insert(path.clone(), content);
        }
        self.remove_origin(&path);
    }

    fn apply_update(
        &mut self,
        source_path: TrackedPath,
        move_path: Option<TrackedPath>,
        old_content: &str,
        overwritten_move_content: Option<&str>,
        new_content: &str,
    ) {
        if !self.current_by_path.contains_key(&source_path)
            && !self.baseline_by_path.contains_key(&source_path)
        {
            let old_content = self.tracked_content(&source_path, old_content);
            self.baseline_by_path
                .insert(source_path.clone(), old_content);
        }

        match move_path {
            Some(dest_path) => {
                if !self.current_by_path.contains_key(&dest_path)
                    && !self.baseline_by_path.contains_key(&dest_path)
                    && let Some(overwritten_move_content) = overwritten_move_content
                {
                    let overwritten_move_content =
                        self.tracked_content(&dest_path, overwritten_move_content);
                    self.baseline_by_path
                        .insert(dest_path.clone(), overwritten_move_content);
                }
                let origin = self
                    .remove_origin(&source_path)
                    .unwrap_or_else(|| source_path.clone());
                self.current_by_path.remove(&source_path);
                let new_content = self.tracked_content(&dest_path, new_content);
                self.current_by_path.insert(dest_path.clone(), new_content);
                self.remove_origin(&dest_path);
                if dest_path != origin {
                    self.destination_by_origin
                        .insert(origin.clone(), dest_path.clone());
                    self.origin_by_current_path.insert(dest_path, origin);
                }
            }
            None => {
                let new_content = self.tracked_content(&source_path, new_content);
                self.current_by_path.insert(source_path, new_content);
            }
        }
    }

    fn tracked_content(&mut self, path: &TrackedPath, content: &str) -> TrackedContent {
        let mode = self
            .current_by_path
            .get(path)
            .and_then(|tracked| tracked.mode.clone())
            .or_else(|| {
                self.baseline_by_path
                    .get(path)
                    .and_then(|tracked| tracked.mode.clone())
            })
            .or_else(|| self.file_mode(path).map(str::to_owned));
        TrackedContent {
            content: content.to_string(),
            mode,
            blob_oid: OnceCell::new(),
        }
    }
}
