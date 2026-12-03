use crate::ErrorKind;

/// What a failed watch installation means for the rest of a recursive walk.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WalkFailure {
    /// Nothing was lost, so the walk carries on.
    Skip,
    /// This path errored, but the rest of the tree will still be walked.
    Report,
    /// The watch limit prevents further additions, so the walk ends here.
    Abort,
}

impl WalkFailure {
    pub(crate) fn of(kind: &ErrorKind) -> Self {
        match kind {
            // TOCTOU: an entry can disappear between being listed and being watched.
            ErrorKind::PathNotFound => Self::Skip,
            ErrorKind::MaxFilesWatch => Self::Abort,
            _ => Self::Report,
        }
    }
}

// Inotify and kqueue manage recursive watches one directory at a time.
pub(crate) mod recursive {
    use crate::paths::{WatchPath, reported_path};
    use std::collections::{BTreeSet, HashMap};
    use std::ops::Bound;
    use std::path::{Path, PathBuf};

    #[derive(Clone, Debug)]
    pub(crate) struct WatchMetadata {
        pub(crate) is_recursive: bool,
        pub(crate) reported_path: PathBuf,
        pub(crate) is_user_watch: bool,
        pub(crate) user_is_recursive: bool,
        pub(crate) user_data: Option<u64>,
    }

    impl WatchPath {
        pub(crate) fn from_parts(
            absolute: PathBuf,
            requested: PathBuf,
            user_data: Option<u64>,
        ) -> Self {
            Self {
                absolute,
                requested,
                user_data,
            }
        }

        pub(crate) fn child(&self, path: PathBuf) -> Self {
            let requested = reported_path(&self.absolute, &self.requested, &path);
            Self::from_parts(path, requested, self.user_data)
        }
    }

    /// Names the entries of one recursive walk after the closest recursive user watch above them,
    /// so an outer walk does not respell what a nested watch already reports.
    ///
    /// Relies on the walk yielding a directory before its contents.
    pub(crate) struct WalkRoots {
        roots: Vec<WatchPath>,
    }

    impl WalkRoots {
        pub(crate) fn new(root: WatchPath) -> Self {
            Self { roots: vec![root] }
        }

        pub(crate) fn entry(
            &mut self,
            path: PathBuf,
            existing: Option<&WatchMetadata>,
        ) -> WatchPath {
            while self.roots.len() > 1
                && !path.starts_with(&self.roots[self.roots.len() - 1].absolute)
            {
                self.roots.pop();
            }

            let entry = self.roots[self.roots.len() - 1].child(path);
            if let Some(nested) =
                existing.filter(|watch| watch.is_user_watch && watch.user_is_recursive)
            {
                self.roots.push(WatchPath::from_parts(
                    entry.absolute.clone(),
                    nested.reported_path.clone(),
                    nested.user_data,
                ));
            }
            entry
        }
    }

    impl WatchMetadata {
        /// Hands the watch of `path` to `root`, the recursive user watch that covers it.
        pub(crate) fn inherit(&mut self, root: &WatchPath, path: PathBuf) {
            let path = root.child(path);
            self.reported_path = path.requested;
            self.user_data = path.user_data;
            self.is_user_watch = false;
            self.user_is_recursive = false;
        }

        pub(crate) fn user_data_for(
            path: &WatchPath,
            is_user_watch: bool,
            existing_watch: Option<&Self>,
        ) -> Option<u64> {
            match existing_watch {
                Some(existing) if !is_user_watch && existing.is_user_watch => existing.user_data,
                _ => path.user_data,
            }
        }

        pub(crate) fn new(
            path: &WatchPath,
            is_recursive: bool,
            is_user_watch: bool,
            existing_watch: Option<&Self>,
        ) -> Self {
            let existing_is_user_watch = existing_watch.is_some_and(|watch| watch.is_user_watch);
            let existing_user_is_recursive =
                existing_watch.is_some_and(|watch| watch.user_is_recursive);
            let existing_is_recursive = existing_watch.is_some_and(|watch| watch.is_recursive);

            let reported_path = match existing_watch {
                Some(existing) if !is_user_watch && existing.is_user_watch => {
                    existing.reported_path.clone()
                }
                _ => path.requested.clone(),
            };
            let user_data = Self::user_data_for(path, is_user_watch, existing_watch);

            Self {
                is_recursive: is_recursive || existing_is_recursive,
                reported_path,
                is_user_watch: is_user_watch || existing_is_user_watch,
                user_is_recursive: if is_user_watch {
                    is_recursive
                } else {
                    existing_user_is_recursive
                },
                user_data,
            }
        }
    }

    pub(crate) fn preserved_watch_mode(
        path: &Path,
        preserved_roots: &HashMap<&Path, bool>,
    ) -> Option<bool> {
        if preserved_roots.is_empty() {
            return None;
        }
        // Non-recursive roots own only themselves; keep looking above them for coverage.
        path.ancestors().find_map(|ancestor| {
            let is_recursive = *preserved_roots.get(ancestor)?;
            (ancestor == path || is_recursive).then_some(is_recursive)
        })
    }

    pub(crate) fn preserved_watch_roots<'a, I>(
        path: &Path,
        remove_recursive: bool,
        watches: I,
    ) -> Vec<(PathBuf, bool)>
    where
        I: IntoIterator<Item = (&'a PathBuf, &'a WatchMetadata)>,
    {
        if remove_recursive {
            Vec::new()
        } else {
            watches
                .into_iter()
                .filter(|(candidate, watch)| {
                    watch.is_user_watch && *candidate != path && candidate.starts_with(path)
                })
                .map(|(path, watch)| (path.clone(), watch.user_is_recursive))
                .collect()
        }
    }

    /// Yields the watched paths at or below `root`.
    ///
    /// Paths compare by component, so a directory sorts directly before its subtree and the cost
    /// depends on the size of the subtree, not the number of watches.
    pub(crate) fn subtree<'a>(
        watch_paths: &'a BTreeSet<PathBuf>,
        root: &'a Path,
    ) -> impl Iterator<Item = &'a PathBuf> {
        watch_paths
            .range::<Path, _>((Bound::Included(root), Bound::Unbounded))
            .take_while(move |path| path.starts_with(root))
    }

    /// Selects the watches to remove or reset among the `descendants` of a removed root watch.
    pub(crate) fn watch_removal_paths<'a>(
        remove_recursive: bool,
        descendants: impl Iterator<Item = (&'a PathBuf, &'a WatchMetadata)>,
    ) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let descendants: Vec<_> = descendants.collect();
        let preserved_roots = descendants
            .iter()
            .filter(|(_, watch)| !remove_recursive && watch.is_user_watch)
            .map(|(path, watch)| (path.as_path(), watch.user_is_recursive))
            .collect::<HashMap<_, _>>();
        let mut remove = Vec::new();
        let mut reset = Vec::new();
        for (candidate, _) in descendants {
            if preserved_roots.contains_key(candidate.as_path()) {
                reset.push(candidate.clone());
            } else if preserved_watch_mode(candidate, &preserved_roots).is_none() {
                remove.push(candidate.clone());
            }
        }
        (remove, reset)
    }

    /// Finds the nearest recursive user watch strictly above `path`.
    ///
    /// Used for dynamic additions and for rebuilding inherited coverage when replacing a watch.
    /// Look up ancestors by path so the cost depends on depth, not the number of watches.
    pub(crate) fn recursive_user_watch_ancestor<'a>(
        path: &Path,
        mut watch_for: impl FnMut(&Path) -> Option<&'a WatchMetadata>,
    ) -> Option<WatchPath> {
        path.ancestors().skip(1).find_map(|ancestor| {
            let watch = watch_for(ancestor)?;
            (watch.is_user_watch && watch.user_is_recursive).then(|| {
                WatchPath::from_parts(
                    ancestor.to_path_buf(),
                    watch.reported_path.clone(),
                    watch.user_data,
                )
            })
        })
    }

    /// Updates a user watch and its inherited descendants without changing OS watches.
    pub(crate) fn update_watch_user_data<'a>(
        root: &Path,
        is_recursive: bool,
        user_data: Option<u64>,
        preserved_roots: &[(PathBuf, bool)],
        watches: impl Iterator<Item = (&'a PathBuf, &'a mut WatchMetadata)>,
    ) {
        // The owned snapshot allows the caller to mutate the watch map during this pass.
        let preserved_roots = preserved_roots
            .iter()
            .map(|(path, recursive)| (path.as_path(), *recursive))
            .collect();
        for (path, watch) in watches {
            if path == root
                || (is_recursive
                    && path.starts_with(root)
                    && preserved_watch_mode(path, &preserved_roots).is_none())
            {
                watch.user_data = user_data;
            }
        }
    }
}
