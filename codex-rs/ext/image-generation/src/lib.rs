//! Thread and configuration callbacks select the image tool settings. The tool owns
//! request execution and cancellation; the backend owns the Images API transport.

// The route-aware Images API future exceeds rustc's default layout query depth.
#![recursion_limit = "256"]

mod backend;
mod extension;
mod tool;

pub use extension::install;

pub(crate) const IMAGE_GEN_NAMESPACE: &str = "image_gen";
pub(crate) const IMAGEGEN_TOOL_NAME: &str = "imagegen";
