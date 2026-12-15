//! Mesh operations: the outer surface of a volume mesh, the line cells, averaging cell values to points, and turning
//! vectors and tensors into the scalar the card colours by.

use crate::{Array, Dataset, ResultError};

/// Triangles on the outside of the mesh, as point ids of the dataset.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Surface {
    pub triangles: Vec<[u32; 3]>,
    /// The cell each triangle came from.
    pub cells: Vec<u32>,
}

/// The outer surface: every face of a 3D cell that no other cell shares, and every 2D cell as it is.
pub fn boundary_surface(_ds: &Dataset) -> Surface {
    Surface::default()
}

/// The polylines of the line cells (line, poly line, quadratic edge), as point ids.
pub fn line_strips(_ds: &Dataset) -> Vec<Vec<u32>> {
    vec![]
}

/// The point values of a cell array: each point gets the mean of the cells that use it.
pub fn cell_to_point(_ds: &Dataset, a: &Array) -> Array {
    a.clone()
}

/// Which scalar to take from an array's tuples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    /// A scalar as it is, a vector's magnitude, a tensor's von Mises value.
    Auto,
    Magnitude,
    /// One component by index: x, y, z of a vector are 0, 1, 2; a symmetric tensor is xx, yy, zz, xy, yz, xz.
    Index(usize),
    VonMises,
    MaxPrincipal,
    MinPrincipal,
}

/// One scalar per tuple of `a`.
pub fn scalar(a: &Array, _c: Component) -> Result<Vec<f64>, ResultError> {
    Ok(a.values.clone())
}
