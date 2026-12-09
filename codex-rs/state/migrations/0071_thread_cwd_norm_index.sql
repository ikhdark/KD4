CREATE INDEX IF NOT EXISTS idx_threads_cwd_norm
    ON threads(lower(replace(cwd, '\', '/')));
