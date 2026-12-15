//! VTK readers: XML unstructured grids (`.vtu`) and poly data (`.vtp`), legacy `.vtk` files, and the two time-series
//! wrappers (`.pvd` collections and `.series` JSON).

use crate::{Dataset, ResultError};
use std::path::Path;

/// Reads a `.vtu` or `.vtp` file into a one-step dataset at time 0.
pub fn read_xml(path: &Path) -> Result<Dataset, ResultError> {
    Err(ResultError::format(path, "VTK XML is not read yet"))
}

/// Reads a legacy `.vtk` file (ASCII or BINARY; UNSTRUCTURED_GRID or POLYDATA) into a one-step dataset at time 0.
pub fn read_legacy(path: &Path) -> Result<Dataset, ResultError> {
    Err(ResultError::format(path, "legacy VTK is not read yet"))
}

/// Reads a ParaView `.pvd` collection: every listed file, in time order, as the steps of one dataset.
pub fn read_pvd(path: &Path) -> Result<Dataset, ResultError> {
    Err(ResultError::format(path, ".pvd is not read yet"))
}

/// Reads a VTK `.series` file (`{"file-series-version": "1.0", "files": [{"name", "time"}]}`) like a `.pvd`.
pub fn read_series(path: &Path) -> Result<Dataset, ResultError> {
    Err(ResultError::format(path, ".series is not read yet"))
}
