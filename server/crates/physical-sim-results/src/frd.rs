//! CalculiX `.frd` results (ASCII): nodes, elements and the result blocks of every step.

use crate::{Dataset, ResultError};
use std::path::Path;

/// Reads a CalculiX `.frd` file. Each result step (one `1PSTEP` group) becomes one step of the dataset.
pub fn read_frd(path: &Path) -> Result<Dataset, ResultError> {
    Err(ResultError::format(path, ".frd is not read yet"))
}
