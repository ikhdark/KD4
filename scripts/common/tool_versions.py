"""Pinned formatter toolchain; running the file prints it for `just install`."""

RUSTFMT_TOOLCHAIN = "nightly-2026-09-12"


if __name__ == "__main__":
    print(RUSTFMT_TOOLCHAIN)
