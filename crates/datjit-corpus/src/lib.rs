//! Offline embedded semantic corpora, filesystem JSON overlays, and external
//! dataset updaters implementing [`datjit_core::ports::CorpusProvider`].
//!
//! - [`CorpusRegistry`] serves embedded semantic data out of the box and lazily
//!   overlays custom locale/shared JSON files from a configured overlay directory.
//! - [`overlay`] handles key/locale validation, weighted sampling, and atomic
//!   `--source key=url` overlay installation.
//! - [`updater`] downloads and normalizes public reference datasets into the
//!   local corpus directory.

pub mod embedded;
pub mod overlay;
pub mod registry;
pub mod updater;
pub mod updater_catalogs;
pub mod updater_ecommerce;
pub mod updater_extra;
pub mod updater_github;
pub mod updater_media;
pub mod updater_odoo;
pub mod updater_taxonomy;
pub mod updater_taxonomy2;

pub use overlay::{
    default_overlay_dir, parse_overlay_entries, update_overlay_sources, valid_locale,
    valid_overlay_key,
};
pub use registry::CorpusRegistry;
