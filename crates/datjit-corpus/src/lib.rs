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
