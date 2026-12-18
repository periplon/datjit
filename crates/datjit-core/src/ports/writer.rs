use std::io::Write;

use crate::error::DatjitError;
use crate::model::DdlDocument;
use crate::ports::generator::GeneratedDataSet;
use crate::ports::options::WriteOptions;

/// Port for writing generated data to an output format.
pub trait OutputWriter: Send + Sync {
    /// Canonical lowercase format name (e.g. `"json"`, `"ndjson"`, `"csv"`, `"yaml"`, `"sql"`).
    fn format(&self) -> &'static str;

    /// Write generated data with optional schema context and runtime formatting options.
    fn write_with_options(
        &self,
        data: &GeneratedDataSet,
        doc: Option<&DdlDocument>,
        dest: &mut dyn Write,
        opts: &WriteOptions,
    ) -> Result<(), DatjitError>;

    /// Write generated data using writer defaults.
    fn write(&self, data: &GeneratedDataSet, dest: &mut dyn Write) -> Result<(), DatjitError> {
        self.write_with_options(data, None, dest, &WriteOptions::default())
    }

    /// Write data for a specific entity only.
    fn write_entity(
        &self,
        entity_name: &str,
        data: &GeneratedDataSet,
        dest: &mut dyn Write,
    ) -> Result<(), DatjitError> {
        let opts = WriteOptions {
            entity_filter: Some(entity_name.to_string()),
            standalone_entity: true,
            ..WriteOptions::default()
        };
        self.write_with_options(data, None, dest, &opts)
    }
}
