//! Simulation results for the simulation card. Engines write many formats; the card draws one. This crate reads the
//! engines' output into a [`Dataset`], derives what the card shows from it (the outer surface, section planes,
//! streamlines, scalar values such as von Mises stress) and builds a [`SimResult`], which [`pages`] cuts into the
//! pages the card fetches.
//!
//! Readers: VTK XML (`.vtu`, `.vtp`) and legacy (`.vtk`), time series (`.pvd`, `.series`), CalculiX (`.frd`), and
//! the result format itself as JSON for motion and plots, plus CSV for plots.

pub mod convert;
pub mod cut;
pub mod dataset;
pub mod frd;
pub mod mesh;
pub mod native;
pub mod result;
pub mod vtk;

pub use convert::{FieldRequest, Request, StreamRequest, convert};
pub use cut::Plane;
pub use dataset::{Array, Dataset, Step, cell};
pub use mesh::Component;
pub use result::{
    BBox, Body, FieldInfo, Object, ParticleSet, Role, Series, Shape, SimResult, pages,
};

/// Why a result could not be read or built. The message is written for the agent: it says what is wrong and, where
/// it can, what to do instead.
#[derive(Debug, thiserror::Error)]
pub enum ResultError {
    #[error("cannot read `{path}`: {source}")]
    Io {
        path: String,
        // Not `#[source]`: the message already includes it, and a chain would print it twice.
        source: std::io::Error,
    },
    /// The file is not what its extension says, or uses a part of the format this crate does not read.
    #[error("`{path}` could not be read: {detail}")]
    Format { path: String, detail: String },
    /// The data was read but breaks a rule (sizes that do not match, an index out of range).
    #[error("the result is not valid: {0}")]
    Invalid(String),
    /// The request names something the result does not have (a field, a component).
    #[error("{0}")]
    Request(String),
}

impl ResultError {
    pub fn io(path: &std::path::Path, source: std::io::Error) -> Self {
        ResultError::Io {
            path: path.display().to_string(),
            source,
        }
    }

    pub fn format(path: &std::path::Path, detail: impl Into<String>) -> Self {
        ResultError::Format {
            path: path.display().to_string(),
            detail: detail.into(),
        }
    }
}
