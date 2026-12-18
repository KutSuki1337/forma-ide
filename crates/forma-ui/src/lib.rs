//! Native Carbon workspace, with one scene for GPU, CPU and offscreen export.
//! No WebView, external editor component or widget toolkit is used.
#![forbid(unsafe_code)]
mod bundled;
mod bytes;
mod db_schema;
mod definition;
mod fold_jobs;
mod folding;
mod form_design;
mod highlights;
mod layout;
mod lexical;
mod minimap;
mod model;
mod project_find;
mod regex_find;
mod render;
mod replace;
mod scene;
mod shell;
mod symbols;
mod tabs;
mod tasks;
mod terminal_panel;
mod text;
mod theme;
mod view;
pub use shell::{run, snapshot};

#[cfg(target_os = "linux")]
mod x11_tiles;
