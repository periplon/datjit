//! Offline embedded semantic corpora, filesystem JSON overlays, and external
//! dataset updaters implementing [`datjit_core::ports::CorpusProvider`].
//!
//! - [`CorpusRegistry`] serves embedded semantic data out of the box and lazily
//!   overlays custom locale/shared JSON files from a configured overlay directory.
//! - [`overlay`] handles key/locale validation, weighted sampling, and atomic
//!   `--source key=url` overlay installation.
//! - [`status`] reports what is installed in a corpus directory.
//! - `updater` downloads and normalizes public reference datasets into the
//!   local corpus directory. It and the overlay download need the `updater` feature, which
//!   is on by default; without it the crate has no network code.

pub mod embedded;
pub mod overlay;
pub mod registry;
pub mod status;
#[cfg(feature = "updater")]
pub mod updater;

#[cfg(feature = "updater")]
mod fetch;
#[cfg(feature = "updater")]
mod install;
#[cfg(feature = "updater")]
mod updater_catalogs;
#[cfg(feature = "updater")]
#[cfg(feature = "updater")]
mod updater_extra;
#[cfg(feature = "updater")]
mod updater_github;
#[cfg(feature = "updater")]
mod updater_media;
#[cfg(feature = "updater")]
mod updater_odoo;
#[cfg(feature = "updater")]
mod updater_taxonomy;
#[cfg(feature = "updater")]
mod updater_taxonomy2;
#[cfg(all(test, feature = "updater"))]
mod updater_tests;

#[cfg(feature = "updater")]
pub use overlay::update_overlay_sources;
pub use overlay::{default_overlay_dir, parse_overlay_entries, valid_locale, valid_overlay_key};
pub use registry::CorpusRegistry;
