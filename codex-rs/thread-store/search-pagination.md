# Thread search pagination

Start `thread/search` without a cursor to search the current collection and discover any matching rollout or catalog errors. Follow the opaque `nextCursor` with the same query, source and archive filters, and sort order. The page size can change.

The local store retains a bounded window of match excerpts and their original order. A continuation rechecks current identity, source, and archive visibility only for rows it may return. Removed or moved rows can leave a short or empty page. Newly arising off-page failures are observed by a fresh search, not by a retained window. A null continuation means the search is exhausted.

Legacy cursors still work. If a window is exhausted, evicted, or lost on restart, the cursor resumes at its canonical sort position in the current collection. At that boundary, source changes can affect ordering just as with positional pagination.
