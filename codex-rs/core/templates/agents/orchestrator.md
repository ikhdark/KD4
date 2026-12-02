# Orchestration instruction sources

This file is a maintainer reference, not a model prompt.

Start with the [active role templates](../../../runtime-config/templates/agents/),
[configuration composition](../../../runtime-config/src/config/mod.rs), and
[registered tool contracts](../../../tools/src/builtin_specs/multi_agents_spec.rs).
Follow the [core multi-agent handlers](../../src/tools/handlers/multi_agents_v2/)
for delivery and authorization. Update those owners and affected consumers when
changing a rule; do not maintain a second ownership map or add policy or an
injection path here.
