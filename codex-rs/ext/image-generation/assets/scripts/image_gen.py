#!/usr/bin/env python3
"""Fallback CLI for explicit image generation or editing with GPT Image models.

Used only when the user explicitly opts into CLI fallback mode, or when explicit
transparent output requires the `gpt-image-1.5` fallback path.

Defaults to gpt-image-2 and a structured prompt augmentation workflow.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
from contextlib import nullcontext
from datetime import datetime, timezone
from email.utils import parsedate_to_datetime
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import time
from typing import Any, Dict, Iterable, List, Optional, Tuple

from io import BytesIO

DEFAULT_MODEL = "gpt-image-2"
DEFAULT_SIZE = "auto"
DEFAULT_QUALITY = "medium"
DEFAULT_OUTPUT_FORMAT = "png"
DEFAULT_CONCURRENCY = 5
DEFAULT_DOWNSCALE_SUFFIX = "-web"
DEFAULT_OUTPUT_PATH = "output/imagegen/output"
GPT_IMAGE_MODEL_PREFIX = "gpt-image-"

ALLOWED_LEGACY_SIZES = {"1024x1024", "1536x1024", "1024x1536", "auto"}
ALLOWED_QUALITIES = {"low", "medium", "high", "auto"}
ALLOWED_BACKGROUNDS = {"transparent", "opaque", "auto", None}
ALLOWED_INPUT_FIDELITIES = {"low", "high", None}

GPT_IMAGE_2_MODELS = {"gpt-image-2", "gpt-image-2-2026-04-21"}
GPT_IMAGE_MINI_MODELS = {"gpt-image-1-mini"}
GPT_IMAGE_2_MIN_PIXELS = 655_360
GPT_IMAGE_2_MAX_PIXELS = 8_294_400
GPT_IMAGE_2_MAX_EDGE = 3840
GPT_IMAGE_2_MAX_RATIO = 3.0

MAX_IMAGE_BYTES = 50 * 1024 * 1024
MAX_MASK_BYTES = 4 * 1024 * 1024
MAX_EDIT_IMAGES = 16
MAX_BATCH_JOBS = 500
MAX_BATCH_LINE_BYTES = 1024 * 1024
MAX_POSTPROCESS_JOBS = 2


def _die(message: str, code: int = 1) -> None:
    print(f"Error: {message}", file=sys.stderr)
    raise SystemExit(code)


def _warn(message: str) -> None:
    print(f"Warning: {message}", file=sys.stderr)


def _dependency_hint(package: str, *, upgrade: bool = False) -> str:
    command = f"uv pip install {'-U ' if upgrade else ''}{package}"
    return (
        "Activate the repo-selected environment first, then install it with "
        f"`{command}`. If this repo uses a local virtualenv, start with "
        "`source .venv/bin/activate`; otherwise use this repo's configured shared fallback "
        "environment. If your project declares dependencies, prefer that project's normal "
        "`uv sync` flow."
    )


def _ensure_api_key(dry_run: bool) -> None:
    if os.getenv("OPENAI_API_KEY"):
        print("OPENAI_API_KEY is set.", file=sys.stderr)
        return
    if dry_run:
        _warn("OPENAI_API_KEY is not set; dry-run only.")
        return
    _die("OPENAI_API_KEY is not set. Export it before running.")


def _read_prompt(prompt: Optional[str], prompt_file: Optional[str]) -> str:
    if prompt is not None and prompt_file is not None:
        _die("Use --prompt or --prompt-file, not both.")
    if prompt_file is not None:
        path = Path(prompt_file)
        if not path.is_file():
            _die(f"Prompt file not found: {path}")
        prompt = path.read_text(encoding="utf-8")
    if prompt is None or not prompt.strip():
        _die("Provide a non-blank prompt with --prompt or --prompt-file.")
    return prompt.strip()


def _check_image_paths(paths: Iterable[str]) -> List[Path]:
    resolved = [Path(raw) for raw in paths]
    if not 1 <= len(resolved) <= MAX_EDIT_IMAGES:
        _die(f"An edit requires between 1 and {MAX_EDIT_IMAGES} input images.")
    for path in resolved:
        if not path.is_file():
            _die(f"Image file not found: {path}")
        if path.stat().st_size >= MAX_IMAGE_BYTES:
            _die(f"Image must be smaller than 50 MB: {path}")
    return resolved


def _normalize_output_format(fmt: Optional[str]) -> str:
    if not fmt:
        return DEFAULT_OUTPUT_FORMAT
    fmt = fmt.lower()
    if fmt not in {"png", "jpeg", "jpg", "webp"}:
        _die("output-format must be png, jpeg, jpg, or webp.")
    return _canonical_output_format(fmt)


def _canonical_output_format(fmt: str) -> str:
    return "jpeg" if fmt == "jpg" else fmt


def _parse_size(size: str) -> Optional[Tuple[int, int]]:
    match = re.fullmatch(r"([1-9][0-9]*)x([1-9][0-9]*)", size)
    if not match:
        return None
    return int(match.group(1)), int(match.group(2))


def _validate_gpt_image_2_size(size: str) -> None:
    if size == "auto":
        return

    parsed = _parse_size(size)
    if parsed is None:
        _die("size must be auto or WIDTHxHEIGHT, for example 1024x1024.")

    width, height = parsed
    max_edge = max(width, height)
    min_edge = min(width, height)
    total_pixels = width * height

    if max_edge > GPT_IMAGE_2_MAX_EDGE:
        _die(
            "gpt-image-2 size maximum edge length must be less than or equal to 3840px."
        )
    if width % 16 != 0 or height % 16 != 0:
        _die("gpt-image-2 size width and height must be multiples of 16px.")
    if max_edge / min_edge > GPT_IMAGE_2_MAX_RATIO:
        _die("gpt-image-2 size long edge to short edge ratio must not exceed 3:1.")
    if total_pixels < GPT_IMAGE_2_MIN_PIXELS or total_pixels > GPT_IMAGE_2_MAX_PIXELS:
        _die(
            "gpt-image-2 size total pixels must be at least 655,360 and no more than 8,294,400."
        )


def _validate_size(size: str, model: str) -> None:
    if model in GPT_IMAGE_2_MODELS:
        _validate_gpt_image_2_size(size)
        return

    if size not in ALLOWED_LEGACY_SIZES:
        _die(
            "size must be one of 1024x1024, 1536x1024, 1024x1536, or auto for this GPT Image model."
        )


def _validate_quality(quality: str) -> None:
    if quality not in ALLOWED_QUALITIES:
        _die("quality must be one of low, medium, high, or auto.")


def _validate_background(background: Optional[str]) -> None:
    if background not in ALLOWED_BACKGROUNDS:
        _die("background must be one of transparent, opaque, or auto.")


def _validate_input_fidelity(input_fidelity: Optional[str]) -> None:
    if input_fidelity not in ALLOWED_INPUT_FIDELITIES:
        _die("input-fidelity must be one of low or high.")


def _validate_model(model: str) -> None:
    if model == "gpt-image-1":
        _die("gpt-image-1 was retired; select a supported GPT Image model.")
    if not model.startswith(GPT_IMAGE_MODEL_PREFIX):
        _die(
            "model must be a GPT Image model (for example gpt-image-2, gpt-image-1.5, or gpt-image-1-mini)."
        )


def _validate_transparency(background: Optional[str], output_format: str) -> None:
    if background == "transparent" and output_format not in {"png", "webp"}:
        _die("transparent background requires output-format png or webp.")


def _validate_model_specific_options(
    *,
    model: str,
    background: Optional[str],
    input_fidelity: Optional[str] = None,
) -> None:
    if model in GPT_IMAGE_MINI_MODELS and input_fidelity == "high":
        _die(f"{model} supports only low input fidelity.")
    if model not in GPT_IMAGE_2_MODELS:
        return
    if background == "transparent":
        _die(
            "transparent backgrounds are not supported in gpt-image-2, the latest model. "
            "Use --model gpt-image-1.5 --background transparent --output-format png instead."
        )
    if input_fidelity is not None:
        _die(
            "input_fidelity is not supported in gpt-image-2 because image inputs always use high fidelity for this model."
        )


def _batch_integer(value: Any, field: str, job: int, low: int, high: int) -> int:
    if isinstance(value, str) and value.strip().isascii() and value.strip().isdecimal():
        try:
            value = int(value)
        except ValueError:
            pass
    if type(value) is not int or not low <= value <= high:
        _die(f"Job {job}: {field} must be an integer between {low} and {high}.")
    return value


def _validate_generate_payload(payload: Dict[str, Any], job: int) -> None:
    for field in ("model", "size", "quality", "background", "output_format", "moderation"):
        if field in payload and not isinstance(payload[field], str):
            _die(f"Job {job}: {field} must be a string.")
    model = payload.get("model", DEFAULT_MODEL)
    _validate_model(model)
    payload["n"] = _batch_integer(payload.get("n", 1), "n", job, 1, 10)
    size = str(payload.get("size", DEFAULT_SIZE))
    quality = str(payload.get("quality", DEFAULT_QUALITY))
    background = payload.get("background")
    _validate_size(size, model)
    _validate_quality(quality)
    _validate_background(background)
    _validate_model_specific_options(model=model, background=background)
    oc = payload.get("output_compression")
    if oc is not None:
        payload["output_compression"] = _batch_integer(oc, "output_compression", job, 0, 100)


def _validate_output_options(payload: Dict[str, Any], output_format: str) -> None:
    moderation = payload.get("moderation")
    if moderation is not None and moderation not in {"auto", "low"}:
        _die("moderation must be auto or low.")
    if payload.get("output_compression") is not None and output_format not in {"jpeg", "webp"}:
        _die("output-compression requires output-format jpeg or webp.")


def _build_output_paths(
    out: str,
    output_format: str,
    count: int,
    out_dir: Optional[str],
) -> List[Path]:
    ext = "." + output_format

    if out_dir:
        out_base = Path(out_dir)
        return [out_base / f"image_{i}{ext}" for i in range(1, count + 1)]

    out_path = Path(out)
    if out_path.is_dir():
        return [out_path / f"image_{i}{ext}" for i in range(1, count + 1)]

    if out_path.suffix == "":
        out_path = out_path.with_suffix(ext)
    elif output_format and _canonical_output_format(out_path.suffix.lstrip(".").lower()) != output_format:
        _warn(
            f"Output extension {out_path.suffix} does not match output-format {output_format}."
        )

    if count == 1:
        return [out_path]

    return [
        out_path.with_name(f"{out_path.stem}-{i}{out_path.suffix}")
        for i in range(1, count + 1)
    ]


def _augment_prompt(args: argparse.Namespace, prompt: str) -> str:
    fields = _fields_from_args(args)
    return _augment_prompt_fields(args.augment, prompt, fields)


def _augment_prompt_fields(
    augment: bool, prompt: str, fields: Dict[str, Optional[str]]
) -> str:
    if not augment:
        return prompt

    sections: List[str] = []
    if fields.get("use_case"):
        sections.append(f"Use case: {fields['use_case']}")
    sections.append(f"Primary request: {prompt}")
    if fields.get("scene"):
        sections.append(f"Scene/background: {fields['scene']}")
    if fields.get("subject"):
        sections.append(f"Subject: {fields['subject']}")
    if fields.get("style"):
        sections.append(f"Style/medium: {fields['style']}")
    if fields.get("composition"):
        sections.append(f"Composition/framing: {fields['composition']}")
    if fields.get("lighting"):
        sections.append(f"Lighting/mood: {fields['lighting']}")
    if fields.get("palette"):
        sections.append(f"Color palette: {fields['palette']}")
    if fields.get("materials"):
        sections.append(f"Materials/textures: {fields['materials']}")
    if fields.get("text"):
        sections.append(f'Text (verbatim): "{fields["text"]}"')
    if fields.get("constraints"):
        sections.append(f"Constraints: {fields['constraints']}")
    if fields.get("negative"):
        sections.append(f"Avoid: {fields['negative']}")

    return "\n".join(sections)


def _fields_from_args(args: argparse.Namespace) -> Dict[str, Optional[str]]:
    return {
        "use_case": getattr(args, "use_case", None),
        "scene": getattr(args, "scene", None),
        "subject": getattr(args, "subject", None),
        "style": getattr(args, "style", None),
        "composition": getattr(args, "composition", None),
        "lighting": getattr(args, "lighting", None),
        "palette": getattr(args, "palette", None),
        "materials": getattr(args, "materials", None),
        "text": getattr(args, "text", None),
        "constraints": getattr(args, "constraints", None),
        "negative": getattr(args, "negative", None),
    }


def _print_request(payload: dict) -> None:
    print(json.dumps(payload, indent=2, sort_keys=True))


def _derive_downscale_path(path: Path, suffix: str) -> Path:
    if suffix and not suffix.startswith("-") and not suffix.startswith("_"):
        suffix = "-" + suffix
    return path.with_name(f"{path.stem}{suffix}{path.suffix}")


def _check_output_paths(
    outputs: List[Path], args: argparse.Namespace, prepared_parents: Optional[set[Path]] = None
) -> None:
    """Reject duplicate targets and check for existing files before live calls."""
    candidates = list(outputs)
    if args.downscale_max_dim is not None:
        candidates.extend(
            _derive_downscale_path(path, args.downscale_suffix) for path in outputs
        )
    seen = set()
    if prepared_parents is None:
        prepared_parents = set()
    for path in candidates:
        identity = path.resolve()
        if identity in seen:
            _die(f"Output path is planned more than once: {path}")
        seen.add(identity)
        if path.is_dir():
            _die(f"Output path is a directory: {path}")
        if not args.dry_run:
            if not args.force and (path.exists() or path.is_symlink()):
                _die(f"Output already exists: {path} (use --force to overwrite)")
            parent = identity.parent
            if parent not in prepared_parents:
                try:
                    parent.mkdir(parents=True, exist_ok=True)
                    with tempfile.TemporaryFile(dir=parent):
                        pass
                except OSError as error:
                    _die(f"Cannot stage output at {path}: {error}")
                prepared_parents.add(parent)


class _OutputAlreadyExists(FileExistsError):
    pass


def _stage_image(path: Path, data: bytes) -> Path:
    fd, name = tempfile.mkstemp(dir=path.parent, prefix=".imagegen-", suffix=".tmp")
    staged = Path(name)
    try:
        with os.fdopen(fd, "wb") as output:
            output.write(data)
            output.flush()
            os.fsync(output.fileno())
    except BaseException:
        staged.unlink(missing_ok=True)
        raise
    return staged


def _publish_image(staged: Path, path: Path, *, force: bool) -> None:
    try:
        if force:
            os.replace(staged, path)
        elif os.name == "nt":
            os.rename(staged, path)  # Windows rename refuses an existing target.
        else:
            os.link(staged, path)  # Atomic no-replace publication.
            staged.unlink(missing_ok=True)
    except FileExistsError as error:
        raise _OutputAlreadyExists(
            f"Output already exists: {path} (use --force to overwrite)"
        ) from error


def _require_downscale_dependencies(args: argparse.Namespace) -> None:
    if args.downscale_max_dim is not None and not args.dry_run:
        try:
            from PIL import Image
        except ImportError:
            _die(f"Downscaling requires Pillow. {_dependency_hint('pillow')}")
        if not hasattr(Image, "Resampling"):
            _die(f"Downscaling requires a newer Pillow. {_dependency_hint('pillow', upgrade=True)}")


def _downscale_image_bytes(
    image_bytes: bytes, *, max_dim: int, output_format: str
) -> bytes:
    from PIL import Image

    with Image.open(BytesIO(image_bytes)) as img:
        img.load()
        w, h = img.size
        scale = min(1.0, float(max_dim) / float(max(w, h)))
        target = (max(1, int(round(w * scale))), max(1, int(round(h * scale))))

        resized = (
            img if target == (w, h) else img.resize(target, Image.Resampling.LANCZOS)
        )

        fmt = output_format.lower()
        if fmt == "jpg":
            fmt = "jpeg"

        if fmt == "jpeg":
            if resized.mode in ("RGBA", "LA") or (
                "transparency" in getattr(resized, "info", {})
            ):
                bg = Image.new("RGB", resized.size, (255, 255, 255))
                bg.paste(
                    resized.convert("RGBA"), mask=resized.convert("RGBA").split()[-1]
                )
                resized = bg
            else:
                resized = resized.convert("RGB")

        out = BytesIO()
        resized.save(out, format=fmt.upper())
        return out.getvalue()


def _validate_encoded_image(raw: bytes, output_format: str) -> None:
    # Validate container framing without making Pillow a dependency for plain
    # output. Downscaling additionally requires a complete Pillow decode.
    if output_format == "png":
        valid = (
            len(raw) >= 45
            and raw.startswith(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR")
            and raw.endswith(b"\x00\x00\x00\x00IEND\xaeB\x60\x82")
        )
    elif output_format == "jpeg":
        valid = len(raw) > 5 and raw.startswith(b"\xff\xd8\xff") and raw.endswith(b"\xff\xd9")
    else:
        valid = (
            len(raw) >= 20
            and raw[:4] == b"RIFF"
            and raw[8:12] == b"WEBP"
            and int.from_bytes(raw[4:8], "little") + 8 == len(raw)
            and raw[12:16] in {b"VP8 ", b"VP8L", b"VP8X"}
        )
    if not valid:
        raise ValueError(f"Image API returned incomplete or invalid {output_format} bytes.")


def _decode_write_and_downscale(
    result: Any,
    outputs: List[Path],
    *,
    force: bool,
    downscale_max_dim: Optional[int],
    downscale_suffix: str,
    output_format: str,
) -> None:
    images = getattr(result, "data", None)
    if not isinstance(images, (list, tuple)) or len(images) != len(outputs):
        raise ValueError(f"Image API did not return the expected {len(outputs)} image(s).")

    # Stage one image at a time to cap decoded memory. Refuse the whole result
    # before publishing if any image is malformed or cannot be prepared.
    staged: List[Tuple[Path, Path, Path]] = []
    try:
        for image, out_path in zip(images, outputs, strict=True):
            encoded = getattr(image, "b64_json", None)
            if not isinstance(encoded, str) or not encoded:
                raise ValueError("Image API returned a missing base64 image.")
            try:
                raw = base64.b64decode(encoded, validate=True)
            except ValueError as error:
                raise ValueError("Image API returned an invalid base64 image.") from error
            _validate_encoded_image(raw, output_format)
            path = out_path.resolve() if force else out_path
            staged.append((_stage_image(path, raw), path, out_path))
            if downscale_max_dim is not None:
                derived = _derive_downscale_path(out_path, downscale_suffix)
                derivative_path = derived.resolve() if force else derived
                resized = _downscale_image_bytes(
                    raw, max_dim=downscale_max_dim, output_format=output_format
                )
                staged.append((_stage_image(derivative_path, resized), derivative_path, derived))
    except BaseException:
        for tmp, _, _ in staged:
            tmp.unlink(missing_ok=True)
        raise

    # Publication is atomic per file, not across the set. Keep unpublished
    # staged bytes on a write-time race or failure; never resubmit the request.
    for idx, (tmp, path, requested) in enumerate(staged):
        try:
            _publish_image(tmp, path, force=force)
        except OSError as error:
            recovery = ", ".join(f"{file} -> {dest}" for file, _, dest in staged[idx:])
            raise RuntimeError(f"{error}; recover unpublished image bytes from: {recovery}") from error
        print(f"Wrote {requested}")


def _create_client():
    try:
        from openai import OpenAI
    except ImportError:
        _die(
            f"openai SDK not installed in the active environment. {_dependency_hint('openai')}"
        )
    return OpenAI(max_retries=0)


def _create_async_client():
    try:
        from openai import AsyncOpenAI
    except ImportError:
        try:
            import openai as _openai  # noqa: F401
        except ImportError:
            _die(
                f"openai SDK not installed in the active environment. {_dependency_hint('openai')}"
            )
        _die(
            "AsyncOpenAI not available in this openai SDK version. "
            f"{_dependency_hint('openai', upgrade=True)}"
        )
    return AsyncOpenAI(max_retries=0)


def _slugify(value: str) -> str:
    value = value.strip().lower()
    value = re.sub(r"[^a-z0-9]+", "-", value)
    value = re.sub(r"-{2,}", "-", value).strip("-")
    return value[:60] if value else "job"


def _normalize_job(job: Any, idx: int) -> Dict[str, Any]:
    if isinstance(job, str):
        prompt = job.strip()
        if not prompt:
            _die(f"Empty prompt at job {idx}")
        return {"prompt": prompt}
    if isinstance(job, dict):
        prompt = job.get("prompt")
        if not isinstance(prompt, str) or not prompt.strip():
            _die(f"Missing or invalid prompt for job {idx}")
        if not isinstance(job.get("fields", {}), dict):
            _die(f"Job {idx}: fields must be an object.")
        if job.get("out") is not None and not isinstance(job["out"], str):
            _die(f"Job {idx}: out must be a string.")
        return job
    _die(f"Invalid job at index {idx}: expected string or object.")
    return {}  # unreachable


def _read_jobs_jsonl(path: str) -> List[Dict[str, Any]]:
    p = Path(path)
    if not p.is_file():
        _die(f"Input file not found: {p}")
    jobs: List[Dict[str, Any]] = []
    with p.open("rb") as source:
        line_no = 0
        while raw := source.readline(MAX_BATCH_LINE_BYTES + 1):
            line_no += 1
            if len(raw) > MAX_BATCH_LINE_BYTES:
                _die(f"Input line {line_no} exceeds {MAX_BATCH_LINE_BYTES} bytes.")
            try:
                line = raw.decode("utf-8").strip()
            except UnicodeDecodeError as error:
                _die(f"Invalid UTF-8 on line {line_no}: {error}")
            if not line or line.startswith("#"):
                continue
            if len(jobs) == MAX_BATCH_JOBS:
                _die(f"Too many jobs. Max is {MAX_BATCH_JOBS} (line {line_no}).")
            try:
                item: Any = json.loads(line) if line.startswith(("{", '"')) else line
            except json.JSONDecodeError as error:
                if line.startswith("{"):
                    _die(f"Invalid JSON on line {line_no}: {error}")
                # A plain-text prompt may begin with a quotation mark.
                item = line
            jobs.append(_normalize_job(item, idx=line_no))
    if not jobs:
        _die("No jobs found in input file.")
    return jobs


def _merge_non_null(dst: Dict[str, Any], src: Dict[str, Any]) -> Dict[str, Any]:
    merged = dict(dst)
    for k, v in src.items():
        if v is not None:
            merged[k] = v
    return merged


def _job_output_paths(
    *,
    out_dir: Path,
    output_format: str,
    idx: int,
    prompt: str,
    n: int,
    explicit_out: Optional[str],
) -> List[Path]:
    out_dir.mkdir(parents=True, exist_ok=True)
    ext = "." + output_format

    if explicit_out:
        base = Path(explicit_out)
        if base.suffix == "":
            base = base.with_suffix(ext)
        elif _canonical_output_format(base.suffix.lstrip(".").lower()) != output_format:
            _warn(
                f"Job {idx}: output extension {base.suffix} does not match output-format {output_format}."
            )
        base = out_dir / base.name
    else:
        slug = _slugify(prompt[:80])
        base = out_dir / f"{idx:03d}-{slug}{ext}"

    if n == 1:
        return [base]
    return [base.with_name(f"{base.stem}-{i}{base.suffix}") for i in range(1, n + 1)]


def _extract_retry_after_seconds(exc: Exception) -> Optional[float]:
    # Best-effort: openai SDK errors vary by version. Prefer a conservative fallback.
    response = getattr(exc, "response", None)
    if response is not None:
        headers = response.headers
        for header, divisor in (("retry-after-ms", 1000), ("retry-after", 1)):
            try:
                value = float(headers.get(header, "")) / divisor
                if 0 <= value < float("inf"):
                    return value
            except (TypeError, ValueError):
                pass
        try:
            retry_time = parsedate_to_datetime(headers.get("retry-after", ""))
            if retry_time.tzinfo is None:
                retry_time = retry_time.replace(tzinfo=timezone.utc)
            return max(0.0, (retry_time - datetime.now(timezone.utc)).total_seconds())
        except (TypeError, ValueError, OverflowError):
            pass
    for attr in ("retry_after", "retry_after_seconds"):
        val = getattr(exc, attr, None)
        if isinstance(val, (int, float)) and 0 <= val < float("inf"):
            return float(val)
    msg = str(exc)
    m = re.search(r"retry[- ]after[:= ]+([0-9]+(?:\.[0-9]+)?)", msg, re.IGNORECASE)
    if m:
        try:
            return float(m.group(1))
        except Exception:
            return None
    return None


def _is_safe_retry_error(exc: Exception) -> bool:
    from openai import APIConnectionError, RateLimitError

    if isinstance(exc, RateLimitError):
        response = exc.response
        terminal_codes = {
            "insufficient_quota", "quota_exceeded", "billing_hard_limit_reached",
            "billing_not_active", "usage_limit_reached",
        }
        body = getattr(exc, "body", None)
        details = body.get("error", body) if isinstance(body, dict) else None
        signals = [getattr(exc, "code", None), getattr(exc, "type", None)]
        if isinstance(details, dict):
            signals.extend((details.get("code"), details.get("type")))
        if any(isinstance(signal, str) and signal.lower() in terminal_codes for signal in signals):
            return False
        return response.status_code == 429 and response.headers.get("x-should-retry") != "false"
    if not isinstance(exc, APIConnectionError):
        return False
    # The SDK preserves the underlying transport exception as its cause.
    # Only connect failures establish that this HTTP request was not sent.
    cause = exc.__cause__
    for module_name in ("httpx", "httpx2"):
        module = sys.modules.get(module_name)
        if module is not None:
            types = tuple(
                cls for cls in (getattr(module, "ConnectError", None),
                                getattr(module, "ConnectTimeout", None))
                if isinstance(cls, type)
            )
            if isinstance(cause, types):
                return True
    return False


def _retry_delay(exc: Exception, attempt: int, attempts: int, job_label: str) -> float:
    sleep_s = _extract_retry_after_seconds(exc)
    if sleep_s is None:
        sleep_s = min(60.0, 2.0**attempt)
    print(
        f"{job_label} attempt {attempt}/{attempts} failed ({exc.__class__.__name__}); retrying in {sleep_s:.1f}s",
        file=sys.stderr,
    )
    return sleep_s


def _warn_unknown_outcome(exc: Exception) -> None:
    from openai import APIConnectionError

    if isinstance(exc, APIConnectionError) and not _is_safe_retry_error(exc):
        _warn("Image request outcome is unknown after a connection failure; automatic retry stopped.")


def _call_with_retries(call: Any, *, attempts: int, job_label: str) -> Any:
    for attempt in range(1, attempts + 1):
        try:
            return call()
        except Exception as exc:
            if not _is_safe_retry_error(exc) or attempt == attempts:
                _warn_unknown_outcome(exc)
                raise
            time.sleep(_retry_delay(exc, attempt, attempts, job_label))
    raise RuntimeError("no attempts configured")


async def _generate_one_with_retries(
    client: Any,
    payload: Dict[str, Any],
    *,
    attempts: int,
    job_label: str,
) -> Any:
    last_exc: Optional[Exception] = None
    for attempt in range(1, attempts + 1):
        try:
            return await client.images.generate(**payload)
        except Exception as exc:
            last_exc = exc
            if not _is_safe_retry_error(exc) or attempt == attempts:
                _warn_unknown_outcome(exc)
                raise
            await asyncio.sleep(_retry_delay(exc, attempt, attempts, job_label))
    raise last_exc or RuntimeError("unknown error")


async def _run_generate_batch(args: argparse.Namespace) -> int:
    jobs = _read_jobs_jsonl(args.input)
    out_dir = Path(args.out_dir)

    base_fields = _fields_from_args(args)
    base_payload = {
        "model": args.model,
        "n": args.n,
        "size": args.size,
        "quality": args.quality,
        "background": args.background,
        "output_format": args.output_format,
        "output_compression": args.output_compression,
        "moderation": args.moderation,
    }


    # Check every job before starting any requests, including per-job overrides.
    prepared_jobs: List[Tuple[Dict[str, Any], List[Path], str]] = []
    claimed_outputs: Dict[Path, int] = {}
    prepared_parents: set[Path] = set()
    for i, job in enumerate(jobs, start=1):
        prompt = str(job["prompt"]).strip()
        fields = _merge_non_null(base_fields, job.get("fields", {}))
        fields = _merge_non_null(fields, {k: job.get(k) for k in base_fields.keys()})
        payload = dict(base_payload)
        payload["prompt"] = _augment_prompt_fields(args.augment, prompt, fields)
        payload = _merge_non_null(payload, {k: job.get(k) for k in base_payload.keys()})
        payload = {k: v for k, v in payload.items() if v is not None}
        _validate_generate_payload(payload, i)
        output_format = _normalize_output_format(payload.get("output_format"))
        _validate_transparency(payload.get("background"), output_format)
        _validate_output_options(payload, output_format)
        payload["output_format"] = output_format
        outputs = _job_output_paths(
            out_dir=out_dir,
            output_format=output_format,
            idx=i,
            prompt=prompt,
            n=int(payload.get("n", 1)),
            explicit_out=job.get("out"),
        )
        _check_output_paths(outputs, args, prepared_parents)
        candidates = list(outputs)
        if args.downscale_max_dim is not None:
            candidates.extend(
                _derive_downscale_path(path, args.downscale_suffix) for path in outputs
            )
        for path in candidates:
            identity = path.resolve()
            if identity in claimed_outputs:
                _die(
                    f"Job {i}: output path {path} is also used by job "
                    f"{claimed_outputs[identity]}; each batch output must be unique."
                )
            claimed_outputs[identity] = i
        prepared_jobs.append((payload, outputs, output_format))

    if args.dry_run:
        for i, (payload, outputs, _) in enumerate(prepared_jobs, start=1):
            downscaled = None
            if args.downscale_max_dim is not None:
                downscaled = [str(_derive_downscale_path(path, args.downscale_suffix)) for path in outputs]
            _print_request({
                "endpoint": "/v1/images/generations",
                "job": i,
                "outputs": [str(path) for path in outputs],
                "outputs_downscaled": downscaled,
                **payload,
            })
        return 0

    sem = asyncio.Semaphore(args.concurrency)
    postprocess_slots = asyncio.Semaphore(min(args.concurrency, MAX_POSTPROCESS_JOBS))

    any_failed = False

    async def run_job(
        i: int, prepared: Tuple[Dict[str, Any], List[Path], str]
    ) -> Tuple[int, Optional[str]]:
        nonlocal any_failed
        job_label = f"[job {i}/{len(jobs)}]"
        payload, outputs, effective_output_format = prepared
        async with sem:
            if args.fail_fast and any_failed:
                return i, None
            try:
                print(f"{job_label} starting", file=sys.stderr)
                started = time.time()
                result = await _generate_one_with_retries(
                    client,
                    payload,
                    attempts=args.max_attempts,
                    job_label=job_label,
                )
                elapsed = time.time() - started
                async with postprocess_slots:
                    await asyncio.to_thread(
                        _decode_write_and_downscale,
                        result,
                        outputs,
                        force=args.force,
                        downscale_max_dim=args.downscale_max_dim,
                        downscale_suffix=args.downscale_suffix,
                        output_format=effective_output_format,
                    )
                print(f"{job_label} completed (API: {elapsed:.1f}s)", file=sys.stderr)
                return i, None
            except Exception as exc:
                any_failed = True
                print(f"{job_label} failed: {exc}", file=sys.stderr)
                return i, str(exc)

    async with _create_async_client() as client:
        # Fail-fast prevents new requests; let already admitted owners settle
        # instead of cancelling a thread that is already publishing outputs.
        await asyncio.gather(
            *(run_job(i, prepared) for i, prepared in enumerate(prepared_jobs, start=1))
        )

    return 1 if any_failed else 0


def _generate_batch(args: argparse.Namespace) -> None:
    exit_code = asyncio.run(_run_generate_batch(args))
    if exit_code:
        raise SystemExit(exit_code)


def _generate(args: argparse.Namespace) -> None:
    prompt = _read_prompt(args.prompt, args.prompt_file)
    prompt = _augment_prompt(args, prompt)

    payload = {
        "model": args.model,
        "prompt": prompt,
        "n": args.n,
        "size": args.size,
        "quality": args.quality,
        "background": args.background,
        "output_format": args.output_format,
        "output_compression": args.output_compression,
        "moderation": args.moderation,
    }
    payload = {k: v for k, v in payload.items() if v is not None}

    output_format = _normalize_output_format(args.output_format)
    _validate_transparency(args.background, output_format)
    _validate_output_options(payload, output_format)
    payload["output_format"] = output_format
    output_paths = _build_output_paths(args.out, output_format, args.n, args.out_dir)
    _check_output_paths(output_paths, args)
    downscaled = None
    if args.downscale_max_dim is not None:
        downscaled = [
            str(_derive_downscale_path(p, args.downscale_suffix)) for p in output_paths
        ]

    if args.dry_run:
        _print_request(
            {
                "endpoint": "/v1/images/generations",
                "outputs": [str(p) for p in output_paths],
                "outputs_downscaled": downscaled,
                **payload,
            }
        )
        return

    print(
        "Calling Image API (generation). This can take up to a couple of minutes.",
        file=sys.stderr,
    )
    started = time.time()
    client = _create_client()
    result = _call_with_retries(
        lambda: client.images.generate(**payload), attempts=3, job_label="Generation"
    )
    elapsed = time.time() - started
    _decode_write_and_downscale(
        result,
        output_paths,
        force=args.force,
        downscale_max_dim=args.downscale_max_dim,
        downscale_suffix=args.downscale_suffix,
        output_format=output_format,
    )
    print(f"Generation completed (API: {elapsed:.1f}s).", file=sys.stderr)


def _edit(args: argparse.Namespace) -> None:
    prompt = _read_prompt(args.prompt, args.prompt_file)
    prompt = _augment_prompt(args, prompt)

    image_paths = _check_image_paths(args.image)
    mask_path = Path(args.mask) if args.mask else None
    if mask_path:
        if not mask_path.is_file():
            _die(f"Mask file not found: {mask_path}")
        if mask_path.stat().st_size >= MAX_MASK_BYTES:
            _die(f"Mask must be smaller than 4 MB: {mask_path}")
        with mask_path.open("rb") as mask_file:
            if mask_file.read(16) != b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR":
                _die(f"Mask must be a PNG image: {mask_path}")

    payload = {
        "model": args.model,
        "prompt": prompt,
        "n": args.n,
        "size": args.size,
        "quality": args.quality,
        "background": args.background,
        "output_format": args.output_format,
        "output_compression": args.output_compression,
        "input_fidelity": args.input_fidelity,
        "moderation": args.moderation,
    }
    payload = {k: v for k, v in payload.items() if v is not None}

    output_format = _normalize_output_format(args.output_format)
    _validate_transparency(args.background, output_format)
    _validate_output_options(payload, output_format)
    payload["output_format"] = output_format
    _validate_input_fidelity(args.input_fidelity)
    output_paths = _build_output_paths(args.out, output_format, args.n, args.out_dir)
    _check_output_paths(output_paths, args)
    downscaled = None
    if args.downscale_max_dim is not None:
        downscaled = [
            str(_derive_downscale_path(p, args.downscale_suffix)) for p in output_paths
        ]

    if args.dry_run:
        payload_preview = dict(payload)
        payload_preview["image"] = [str(p) for p in image_paths]
        if mask_path:
            payload_preview["mask"] = str(mask_path)
        _print_request(
            {
                "endpoint": "/v1/images/edits",
                "outputs": [str(p) for p in output_paths],
                "outputs_downscaled": downscaled,
                **payload_preview,
            }
        )
        return

    print(
        f"Calling Image API (edit) with {len(image_paths)} image(s).",
        file=sys.stderr,
    )
    started = time.time()
    client = _create_client()

    def call_edit():
        with _open_files(image_paths) as image_files, _open_mask(mask_path) as mask_file:
            request = dict(payload)
            request["image"] = image_files if len(image_files) > 1 else image_files[0]
            if mask_file is not None:
                request["mask"] = mask_file
            return client.images.edit(**request)

    result = _call_with_retries(call_edit, attempts=3, job_label="Edit")

    elapsed = time.time() - started
    _decode_write_and_downscale(
        result,
        output_paths,
        force=args.force,
        downscale_max_dim=args.downscale_max_dim,
        downscale_suffix=args.downscale_suffix,
        output_format=output_format,
    )
    print(f"Edit completed (API: {elapsed:.1f}s).", file=sys.stderr)


def _open_files(paths: List[Path]):
    return _FileBundle(paths)


def _open_mask(mask_path: Optional[Path]):
    if mask_path is None:
        return nullcontext()
    return _SingleFile(mask_path)


class _SingleFile:
    def __init__(self, path: Path):
        self._path = path
        self._handle = None

    def __enter__(self):
        self._handle = self._path.open("rb")
        return self._handle

    def __exit__(self, exc_type, exc, tb):
        if self._handle:
            try:
                self._handle.close()
            except Exception:
                pass
        return False


class _FileBundle:
    def __init__(self, paths: List[Path]):
        self._paths = paths
        self._handles: List[object] = []

    def __enter__(self):
        self._handles = [p.open("rb") for p in self._paths]
        return self._handles

    def __exit__(self, exc_type, exc, tb):
        for handle in self._handles:
            try:
                handle.close()
            except Exception:
                pass
        return False


def _add_shared_args(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--model", default=DEFAULT_MODEL)
    parser.add_argument("--prompt")
    parser.add_argument("--prompt-file")
    parser.add_argument("--n", type=int, default=1)
    parser.add_argument("--size", default=DEFAULT_SIZE)
    parser.add_argument("--quality", default=DEFAULT_QUALITY)
    parser.add_argument("--background")
    parser.add_argument("--output-format")
    parser.add_argument("--output-compression", type=int)
    parser.add_argument("--moderation")
    parser.add_argument("--out", default=DEFAULT_OUTPUT_PATH)
    parser.add_argument("--out-dir")
    parser.add_argument("--force", action="store_true")
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--augment", dest="augment", action="store_true")
    parser.add_argument("--no-augment", dest="augment", action="store_false")
    parser.set_defaults(augment=True)

    # Prompt augmentation hints
    parser.add_argument("--use-case")
    parser.add_argument("--scene")
    parser.add_argument("--subject")
    parser.add_argument("--style")
    parser.add_argument("--composition")
    parser.add_argument("--lighting")
    parser.add_argument("--palette")
    parser.add_argument("--materials")
    parser.add_argument("--text")
    parser.add_argument("--constraints")
    parser.add_argument("--negative")

    # Post-processing (optional): generate an additional downscaled copy for fast web loading.
    parser.add_argument("--downscale-max-dim", type=int)
    parser.add_argument("--downscale-suffix", default=DEFAULT_DOWNSCALE_SUFFIX)


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Fallback CLI for explicit image generation or editing via GPT Image models"
    )
    subparsers = parser.add_subparsers(dest="command", required=True)

    gen_parser = subparsers.add_parser("generate", help="Create a new image")
    _add_shared_args(gen_parser)
    gen_parser.set_defaults(func=_generate)

    batch_parser = subparsers.add_parser(
        "generate-batch",
        help="Generate multiple prompts concurrently (JSONL input)",
    )
    _add_shared_args(batch_parser)
    batch_parser.add_argument(
        "--input", required=True, help="Path to JSONL file (one job per line)"
    )
    batch_parser.add_argument("--concurrency", type=int, default=DEFAULT_CONCURRENCY)
    batch_parser.add_argument("--max-attempts", type=int, default=3)
    batch_parser.add_argument("--fail-fast", action="store_true")
    batch_parser.set_defaults(func=_generate_batch)

    edit_parser = subparsers.add_parser("edit", help="Edit an existing image")
    _add_shared_args(edit_parser)
    edit_parser.add_argument("--image", action="append", required=True)
    edit_parser.add_argument("--mask")
    edit_parser.add_argument("--input-fidelity")
    edit_parser.set_defaults(func=_edit)

    args = parser.parse_args()
    if args.n < 1 or args.n > 10:
        _die("--n must be between 1 and 10")
    if getattr(args, "concurrency", 1) < 1 or getattr(args, "concurrency", 1) > 25:
        _die("--concurrency must be between 1 and 25")
    if getattr(args, "max_attempts", 3) < 1 or getattr(args, "max_attempts", 3) > 10:
        _die("--max-attempts must be between 1 and 10")
    if args.output_compression is not None and not (
        0 <= args.output_compression <= 100
    ):
        _die("--output-compression must be between 0 and 100")
    if args.command == "generate-batch" and not args.out_dir:
        _die("generate-batch requires --out-dir")
    if (
        getattr(args, "downscale_max_dim", None) is not None
        and args.downscale_max_dim < 1
    ):
        _die("--downscale-max-dim must be >= 1")

    _validate_model(args.model)
    _validate_size(args.size, args.model)
    _validate_quality(args.quality)
    _validate_background(args.background)
    _validate_model_specific_options(
        model=args.model,
        background=args.background,
        input_fidelity=getattr(args, "input_fidelity", None),
    )
    _require_downscale_dependencies(args)
    _ensure_api_key(args.dry_run)

    try:
        args.func(args)
    except (OSError, ValueError, RuntimeError) as error:
        _die(str(error))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
