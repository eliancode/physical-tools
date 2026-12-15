//! Cuts through a volume mesh: section planes and streamlines, for the flow view.

use crate::Dataset;

/// A plane through `origin` with normal `normal` (need not be unit length).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plane {
    pub origin: [f64; 3],
    pub normal: [f64; 3],
}

/// The cut of a plane through the 3D cells. Each vertex lies on an edge between two dataset points, so any point
/// array can be interpolated onto it: `value = (1 - t) * value[a] + t * value[b]`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Section {
    pub positions: Vec<[f64; 3]>,
    /// `(a, b, t)` per vertex.
    pub interp: Vec<(u32, u32, f64)>,
    pub triangles: Vec<[u32; 3]>,
    /// 3D cells the cut could not use (polyhedra), so a section with holes can say why.
    pub skipped_cells: usize,
}

/// Cuts the 3D cells of `ds` with `plane`. 2D and 1D cells are ignored.
pub fn plane_section(_ds: &Dataset, _plane: Plane) -> Section {
    Section::default()
}

/// Where streamlines start and how far they go.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamOptions {
    pub seeds: Vec<[f64; 3]>,
    /// Integration steps per streamline and direction, at most.
    pub max_steps: usize,
    /// Step length as a fraction of the local cell size.
    pub step_fraction: f64,
    /// Trace upstream too, not only downstream.
    pub both_directions: bool,
}

/// One streamline: its points, and for each point the dataset points and weights to interpolate any point array.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Streamline {
    pub points: Vec<[f64; 3]>,
    /// Up to four `(point id, weight)` pairs per point, weights summing to 1.
    pub weights: Vec<Vec<(u32, f64)>>,
}

/// Streamlines of the point vector field `velocity` (one `[x, y, z]` per dataset point) from each seed.
pub fn streamlines(
    _ds: &Dataset,
    _velocity: &[[f64; 3]],
    _opts: &StreamOptions,
) -> Vec<Streamline> {
    vec![]
}
