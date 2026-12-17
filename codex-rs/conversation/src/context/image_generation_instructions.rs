use std::fmt::Display;
use std::path::Path;

pub const IMAGE_WORKFLOW_LOCATOR: &str = "context:imagegen";

pub fn image_generation_workflow(assets: &Path) -> String {
    format!(
        "## Raster image workflow\n\
         Use the built-in image tool for raster work, one call per asset or variant. Use vectors or code-native rendering where appropriate, not as substitutes for requested raster assets. \
         For image work, consult the bundled `references/prompting.md` and `references/sample-prompts.md` under `{}` on the Codex host (locate a readable copy if remote). \
         Label reference roles apart from edit targets, locate or ask for missing targets, preserve exact text and constraints, add only useful framing (not new requirements), and inspect and iterate one change at a time. \
         For simple transparency use a contrasting chroma key, `scripts/remove_chroma_key.py` (Pillow), and validate alpha and edges. \
         Use `scripts/image_gen.py` only when explicitly requested (CLI/API/model) or with informed consent for fallback: tool unavailable, chroma key failed, or native transparency/complex cutouts needed. \
         Attachments do not authorize CLI use; neither do ordinary quality, size, destination, or batch requests. \
         For authorized CLI work consult `references/cli.md` and `references/image-api.md` (`references/codex-network.md` for network issues). \
         Native transparency requires `gpt-image-1.5 --background transparent --output-format png`; do not switch models silently. \
         Use `generate-batch` with one job per generated asset (`n` for variants), or `edit` for edits; it needs a local `OPENAI_API_KEY`, unlike the built-in tool. Never ask for secrets in chat. \
         Unless preview-only, copy finals to their destination with versioned names unless overwrite is authorized, keep originals, and verify integration.",
        assets.display()
    )
}

/// Maximum size of the extension's model-facing generated-image path hint.
const MAX_IMAGE_GENERATION_OUTPUT_HINT_BYTES: usize = 1024;
const IMAGE_PRESERVATION_HINT: &str = "If you need to use a generated image at another path, copy it and leave the original in place unless the user explicitly asks you to delete it.";

/// Omits oversized path details while retaining the image-preservation instruction.
pub fn extension_image_generation_output_hint(
    image_output_dir: impl Display,
    image_output_path: impl Display,
) -> Option<String> {
    let image_output_path = image_output_path.to_string();
    let hint = if Path::new(&image_output_path).is_absolute() {
        // The saved path already locates the image; repeating its parent can
        // push an otherwise usable path over the hint's byte budget.
        format!("The generated image was saved to {image_output_path}.\n{IMAGE_PRESERVATION_HINT}")
    } else {
        format!(
            "Generated images are saved to {image_output_dir} as {image_output_path} by default.\n{IMAGE_PRESERVATION_HINT}"
        )
    };
    Some(if hint.len() <= MAX_IMAGE_GENERATION_OUTPUT_HINT_BYTES {
        hint
    } else {
        IMAGE_PRESERVATION_HINT.to_string()
    })
}

