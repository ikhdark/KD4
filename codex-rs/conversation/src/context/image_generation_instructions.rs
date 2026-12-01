use std::fmt::Display;
use std::path::Path;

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

