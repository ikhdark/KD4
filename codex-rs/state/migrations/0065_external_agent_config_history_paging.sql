CREATE INDEX external_agent_config_imports_history_order
    ON external_agent_config_imports (completed_at_ms DESC, import_id ASC);
