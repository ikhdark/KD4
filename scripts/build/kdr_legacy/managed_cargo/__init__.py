"""Implementation owners for the managed Cargo runner."""

# Bind evidence to the command facade and every owned implementation module.
RUNNER_SOURCE_PATHS = (
    "scripts/build/rust_build_status.py",
    "scripts/build/rust_build_status_support.py",
    "scripts/build/managed_cargo/__init__.py",
    "scripts/build/managed_cargo/build_context.py",
    "scripts/build/managed_cargo/bundle.py",
    "scripts/build/managed_cargo/cargo_command.py",
    "scripts/build/managed_cargo/execution.py",
    "scripts/build/managed_cargo/locking.py",
    "scripts/build/managed_cargo/paths.py",
    "scripts/build/managed_cargo/pruning.py",
    "scripts/build/managed_cargo/reservation.py",
    "scripts/build/managed_cargo/source_tree.py",
    "scripts/build/managed_cargo/status.py",
    "scripts/build/managed_cargo/timing.py",
    "scripts/common/benchmark_attribution.py",
)
