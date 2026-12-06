"""Compatibility import for KD4's package Cargo build implementation."""

import sys
from scripts.build import package_cargo

sys.modules[__name__] = package_cargo
