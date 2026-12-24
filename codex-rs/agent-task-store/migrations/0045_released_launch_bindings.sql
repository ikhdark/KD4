-- Preserve the original provisional identity without reserving a live path.
CREATE TABLE released_launch_bindings AS
SELECT assignment_id, attempt_id, root_session_id, agent_path, task_name, thread_id, bound_at, updated_at, launch_owner FROM agent_task_bindings WHERE 0;
CREATE UNIQUE INDEX released_launch_attempt ON released_launch_bindings(attempt_id);
