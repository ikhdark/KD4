// The route-aware Search API future exceeds rustc's default layout query depth.
#![recursion_limit = "256"]

mod extension;
mod history;
mod output;
mod schema;
mod tool;

pub use extension::install;
