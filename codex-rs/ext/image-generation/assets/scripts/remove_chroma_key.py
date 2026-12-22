#!/usr/bin/env python3
"""Remove a solid chroma-key background from an image.

This helper supports the image generation tool’s built-in-first transparent workflow:
generate an image on a flat key color, then convert that key color to alpha.
"""

from __future__ import annotations

import argparse
from io import BytesIO
import os
from pathlib import Path
import re
from statistics import median
import sys
import tempfile
from typing import Tuple


Color = Tuple[int, int, int]
KEY_DOMINANCE_THRESHOLD = 16.0
ALPHA_NOISE_FLOOR = 8


def _die(message: str, code: int = 1) -> None:
    print(f"Error: {message}", file=sys.stderr)
    raise SystemExit(code)


def _dependency_hint(package: str) -> str:
    return (
        "Activate the repo-selected environment first, then install it with "
        f"`uv pip install {package}`. If this repo uses a local virtualenv, start with "
        "`source .venv/bin/activate`; otherwise use this repo's configured shared fallback "
        "environment."
    )


def _load_pillow():
    try:
        from PIL import Image, ImageFilter
    except ImportError:
        _die(f"Pillow is required for chroma-key removal. {_dependency_hint('pillow')}")
    return Image, ImageFilter


def _parse_key_color(raw: str) -> Color:
    value = raw.strip()
    match = re.fullmatch(r"#?([0-9a-fA-F]{6})", value)
    if not match:
        _die("key color must be a hex RGB value like #00ff00.")
    hex_value = match.group(1)
    return (
        int(hex_value[0:2], 16),
        int(hex_value[2:4], 16),
        int(hex_value[4:6], 16),
    )


def _validate_args(args: argparse.Namespace) -> None:
    if not 0 <= args.tolerance <= 255:
        _die("--tolerance must be between 0 and 255.")
    if not 0 <= args.transparent_threshold <= 255:
        _die("--transparent-threshold must be between 0 and 255.")
    if not 0 <= args.opaque_threshold <= 255:
        _die("--opaque-threshold must be between 0 and 255.")
    if args.soft_matte and args.transparent_threshold >= args.opaque_threshold:
        _die("--transparent-threshold must be lower than --opaque-threshold.")
    if not 0 <= args.edge_feather <= 64:
        _die("--edge-feather must be between 0 and 64.")
    if not 0 <= args.edge_contract <= 16:
        _die("--edge-contract must be between 0 and 16.")

    src = Path(args.input)
    if not src.exists():
        _die(f"Input image not found: {src}")

    out = Path(args.out)
    if out.exists() and not args.force:
        _die(f"Output already exists: {out} (use --force to overwrite)")

    if out.suffix.lower() not in {".png", ".webp"}:
        _die("--out must end in .png or .webp so the alpha channel is preserved.")


def _channel_distance(a: Color, b: Color) -> int:
    return max(abs(a[0] - b[0]), abs(a[1] - b[1]), abs(a[2] - b[2]))


def _clamp_channel(value: float) -> int:
    return max(0, min(255, int(round(value))))


def _smoothstep(value: float) -> float:
    value = max(0.0, min(1.0, value))
    return value * value * (3.0 - 2.0 * value)


def _soft_alpha(
    distance: int, transparent_threshold: float, opaque_threshold: float
) -> int:
    if distance <= transparent_threshold:
        return 0
    if distance >= opaque_threshold:
        return 255
    ratio = (float(distance) - transparent_threshold) / (
        opaque_threshold - transparent_threshold
    )
    return _clamp_channel(255.0 * _smoothstep(ratio))


def _minimum_foreground_coverage(rgb: Color, key: Color) -> float:
    # For C = a*F + (1-a)*K, bound a by requiring every F channel
    # to remain in its representable range. One pixel does not determine a.
    return max(
        (observed - backdrop) / (255 - backdrop)
        if observed > backdrop
        else (backdrop - observed) / backdrop
        if observed < backdrop
        else 0.0
        for observed, backdrop in zip(rgb, key)
    )


def _spill_channels(key: Color) -> tuple[tuple[int, ...], tuple[int, ...]]:
    key_max = max(key)
    keyed = tuple(
        idx for idx, value in enumerate(key) if value >= max(128, key_max - 16)
    )
    others = tuple(idx for idx in range(3) if idx not in keyed)
    return (keyed, others) if others and keyed else ((), ())


def _looks_key_colored(
    rgb: Color, keyed: tuple[int, ...], others: tuple[int, ...], distance: int
) -> bool:
    if distance <= 32 or not keyed:
        return True
    return (
        min(rgb[idx] for idx in keyed) - max(rgb[idx] for idx in others)
        >= KEY_DOMINANCE_THRESHOLD
    )


def _unmix_edge(rgb: Color, key: Color, coverage: int) -> Color:
    # The caller drops very low coverage instead of amplifying quantization
    # noise. Unmix straight RGB using matte coverage, not composed input alpha.
    return (
        _clamp_channel((rgb[0] * 255 - key[0] * (255 - coverage)) / coverage),
        _clamp_channel((rgb[1] * 255 - key[1] * (255 - coverage)) / coverage),
        _clamp_channel((rgb[2] * 255 - key[2] * (255 - coverage)) / coverage),
    )


def _cap_opaque_spill(rgb: Color, keyed: tuple[int, ...], others: tuple[int, ...]) -> Color:
    if not keyed:
        return rgb
    cap = max(rgb[idx] for idx in others)
    channels = list(rgb)
    for idx in keyed:
        channels[idx] = min(channels[idx], cap)
    return channels[0], channels[1], channels[2]


def _apply_alpha_to_image(
    image,
    *,
    key: Color,
    tolerance: int,
    spill_cleanup: bool,
    soft_matte: bool,
    transparent_threshold: float,
    opaque_threshold: float,
) -> int:
    pixels = image.load()
    width, height = image.size
    matched = 0
    keyed, others = _spill_channels(key)

    for y in range(height):
        for x in range(width):
            red, green, blue, alpha = pixels[x, y]
            if alpha == 0:
                continue
            rgb = (red, green, blue)
            distance = _channel_distance(rgb, key)
            key_like = (soft_matte or spill_cleanup) and _looks_key_colored(
                rgb, keyed, others, distance
            )
            if soft_matte and distance >= opaque_threshold:
                coverage = 255
            elif soft_matte and key_like:
                coverage = _soft_alpha(distance, transparent_threshold, opaque_threshold)
                if coverage:
                    coverage = max(
                        coverage, _clamp_channel(255 * _minimum_foreground_coverage(rgb, key))
                    )
            else:
                coverage = 0 if distance <= tolerance else 255

            output_alpha = round(coverage * alpha / 255)
            if coverage < 255:
                matched += 1
                if output_alpha <= ALPHA_NOISE_FLOOR:
                    pixels[x, y] = (0, 0, 0, 0)
                    continue

            if spill_cleanup and key_like:
                if soft_matte and alpha == 255 and coverage < 255:
                    rgb = _unmix_edge(rgb, key, coverage)
                elif not soft_matte and distance <= max(32, tolerance + 16):
                    # Only touch retained pixels close to the key in hard mode;
                    # unrelated foreground colors do not acquire a new matte.
                    cleaned = _cap_opaque_spill(rgb, keyed, others)
                    matched += cleaned != rgb
                    rgb = cleaned
            pixels[x, y] = (*rgb, output_alpha)

    return matched


def _contract_alpha(image, pixels: int):
    if pixels == 0:
        return image

    _, ImageFilter = _load_pillow()
    alpha = image.getchannel("A")
    for _ in range(pixels):
        alpha = alpha.filter(ImageFilter.MinFilter(3))
    image.putalpha(alpha)
    return image


def _apply_edge_feather(image, radius: float):
    if radius == 0:
        return image

    Image, ImageFilter = _load_pillow()
    # Blur premultiplied color and alpha together. At the edge this extends
    # visible foreground color, not transparent pixels' hidden RGB.
    blurred = tuple(
        channel.filter(ImageFilter.GaussianBlur(radius=radius))
        for channel in image.convert("RGBa").split()
    )
    return Image.merge("RGBa", blurred).convert("RGBA")


def _encode_image(image, output_format: str) -> bytes:
    out = BytesIO()
    image.save(out, format=output_format.upper())
    return out.getvalue()


def _alpha_counts(image) -> tuple[int, int, int]:
    bins = image.getchannel("A").histogram()
    return image.width * image.height, bins[0], sum(bins[1:255])


def _sample_border_key(image, mode: str) -> Color:
    width, height = image.size
    pixels = image.load()
    samples: list[Color] = []
    short_edge = min(width, height)

    def add(x: int, y: int) -> None:
        red, green, blue, alpha = pixels[x, y]
        if alpha == 255:
            samples.append((red, green, blue))

    if mode == "corners":
        patch = max(1, min(12, short_edge // 16))
        for top in sorted({0, height - patch}):
            for left in sorted({0, width - patch}):
                for y in range(top, top + patch):
                    for x in range(left, left + patch):
                        add(x, y)
    else:
        band = max(1, min(6, short_edge // 16))
        rows = sorted(set(range(band)) | set(range(height - band, height)))
        columns = sorted(set(range(band)) | set(range(width - band, width)))
        for y in rows:
            for x in range(0, width, max(1, width // 256)):
                add(x, y)
        for x in columns:
            for y in range(band, height - band, max(1, height // 256)):
                add(x, y)

    if not samples:
        _die("No opaque border samples; provide an explicit --key-color.")
    key = (
        int(round(median(sample[0] for sample in samples))),
        int(round(median(sample[1] for sample in samples))),
        int(round(median(sample[2] for sample in samples))),
    )
    if sum(_channel_distance(sample, key) <= 24 for sample in samples) * 2 <= len(samples):
        _die("Border key is ambiguous; provide an explicit --key-color.")
    return key


def _remove_chroma_key(args: argparse.Namespace) -> None:
    Image, _ = _load_pillow()
    src = Path(args.input)
    out = Path(args.out)

    from PIL import ImageOps

    with Image.open(src) as image:
        rgba = ImageOps.exif_transpose(image).convert("RGBA")
    key = (
        _sample_border_key(rgba, args.auto_key)
        if args.auto_key != "none"
        else _parse_key_color(args.key_color)
    )

    matched = _apply_alpha_to_image(
        rgba,
        key=key,
        tolerance=args.tolerance,
        spill_cleanup=args.spill_cleanup,
        soft_matte=args.soft_matte,
        transparent_threshold=args.transparent_threshold,
        opaque_threshold=args.opaque_threshold,
    )
    rgba = _contract_alpha(rgba, args.edge_contract)
    rgba = _apply_edge_feather(rgba, args.edge_feather)

    total, transparent_after, partial_after = _alpha_counts(rgba)

    target = out.resolve() if args.force else out
    target.parent.mkdir(parents=True, exist_ok=True)
    output_format = "PNG" if out.suffix.lower() == ".png" else "WEBP"
    encoded = _encode_image(rgba, output_format)
    fd, name = tempfile.mkstemp(dir=target.parent, prefix=".chroma-", suffix=".tmp")
    staged = Path(name)
    try:
        with os.fdopen(fd, "wb") as output:
            output.write(encoded)
            output.flush()
            os.fsync(output.fileno())
        if args.force:
            os.replace(staged, target)
        elif os.name == "nt":
            os.rename(staged, target)
        else:
            os.link(staged, target)
    except FileExistsError:
        _die(f"Output already exists: {out} (use --force to overwrite)")
    finally:
        staged.unlink(missing_ok=True)

    print(f"Wrote {out}")
    print(f"Key color: #{key[0]:02x}{key[1]:02x}{key[2]:02x}")
    print(f"Transparent pixels: {transparent_after}/{total}")
    print(f"Partially transparent pixels: {partial_after}/{total}")
    if matched == 0:
        print(
            "Warning: no pixels matched the key color before feathering.",
            file=sys.stderr,
        )


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Remove a solid chroma-key background and write an image with alpha."
    )
    parser.add_argument("--input", required=True, help="Input image path.")
    parser.add_argument("--out", required=True, help="Output .png or .webp path.")
    parser.add_argument(
        "--key-color",
        default="#00ff00",
        help="Hex RGB key color to remove, for example #00ff00.",
    )
    parser.add_argument(
        "--tolerance",
        type=int,
        default=12,
        help="Hard-key per-channel tolerance for matching the key color, 0-255.",
    )
    parser.add_argument(
        "--auto-key",
        choices=["none", "corners", "border"],
        default="none",
        help="Sample the key color from image corners or border instead of --key-color.",
    )
    parser.add_argument(
        "--soft-matte",
        action="store_true",
        help="Use a smooth alpha ramp between transparent and opaque thresholds.",
    )
    parser.add_argument(
        "--transparent-threshold",
        type=float,
        default=12.0,
        help="Soft-matte distance at or below which pixels become fully transparent.",
    )
    parser.add_argument(
        "--opaque-threshold",
        type=float,
        default=96.0,
        help="Soft-matte distance at or above which pixels become fully opaque.",
    )
    parser.add_argument(
        "--edge-feather",
        type=float,
        default=0.0,
        help="Optional alpha blur radius for softened edges, 0-64.",
    )
    parser.add_argument(
        "--edge-contract",
        type=int,
        default=0,
        help="Shrink the visible alpha matte by this many pixels before feathering.",
    )
    parser.add_argument(
        "--spill-cleanup",
        dest="spill_cleanup",
        action="store_true",
        help="Reduce obvious key-color spill on opaque pixels.",
    )
    parser.add_argument(
        "--despill",
        dest="spill_cleanup",
        action="store_true",
        help="Alias for --spill-cleanup; decontaminate key-color edge spill.",
    )
    parser.add_argument(
        "--force", action="store_true", help="Overwrite an existing output file."
    )
    return parser


def main() -> None:
    parser = _build_parser()
    args = parser.parse_args()
    _validate_args(args)
    _remove_chroma_key(args)


if __name__ == "__main__":
    main()
