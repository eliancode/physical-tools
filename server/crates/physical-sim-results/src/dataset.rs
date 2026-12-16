//! [`Dataset`]: a mesh with data per time step, the way an engine wrote it. Every reader (VTK, CalculiX `.frd`)
//! produces one, and everything after the readers (the surface, sections, streamlines, the card's result) works from
//! it, so a new engine format only needs a reader.

use crate::ResultError;

/// VTK cell type ids. Readers of other formats map their element types onto these, so the rest of the crate knows
/// one numbering. Node order within a cell follows VTK's.
pub mod cell {
    pub const VERTEX: u8 = 1;
    pub const POLY_VERTEX: u8 = 2;
    pub const LINE: u8 = 3;
    pub const POLY_LINE: u8 = 4;
    pub const TRIANGLE: u8 = 5;
    pub const TRIANGLE_STRIP: u8 = 6;
    pub const POLYGON: u8 = 7;
    pub const PIXEL: u8 = 8;
    pub const QUAD: u8 = 9;
    pub const TETRA: u8 = 10;
    pub const VOXEL: u8 = 11;
    pub const HEXAHEDRON: u8 = 12;
    pub const WEDGE: u8 = 13;
    pub const PYRAMID: u8 = 14;
    pub const QUADRATIC_EDGE: u8 = 21;
    pub const QUADRATIC_TRIANGLE: u8 = 22;
    pub const QUADRATIC_QUAD: u8 = 23;
    pub const QUADRATIC_TETRA: u8 = 24;
    pub const QUADRATIC_HEXAHEDRON: u8 = 25;
    pub const QUADRATIC_WEDGE: u8 = 26;
    pub const QUADRATIC_PYRAMID: u8 = 27;
    pub const BIQUADRATIC_QUAD: u8 = 28;
    pub const TRIQUADRATIC_HEXAHEDRON: u8 = 29;
    /// A cell bounded by arbitrary polygons. Its connectivity lists its unique points; its faces are in
    /// [`super::Dataset::polyhedra`].
    pub const POLYHEDRON: u8 = 42;

    /// How many of a cell's first nodes are its corners, which is all the drawing needs: the corner nodes of the
    /// quadratic cells come first in VTK's order. `None` for types whose size varies (poly line, polygon, strip) or
    /// that this crate does not draw.
    pub fn corners(kind: u8) -> Option<usize> {
        Some(match kind {
            VERTEX => 1,
            LINE | QUADRATIC_EDGE => 2,
            TRIANGLE | QUADRATIC_TRIANGLE => 3,
            PIXEL | QUAD | QUADRATIC_QUAD | BIQUADRATIC_QUAD => 4,
            TETRA | QUADRATIC_TETRA => 4,
            VOXEL | HEXAHEDRON | QUADRATIC_HEXAHEDRON | TRIQUADRATIC_HEXAHEDRON => 8,
            WEDGE | QUADRATIC_WEDGE => 6,
            PYRAMID | QUADRATIC_PYRAMID => 5,
            _ => return None,
        })
    }

    /// The cell's dimension: 0 for points, 1 for lines, 2 for faces, 3 for solids. `None` for unknown types.
    pub fn dimension(kind: u8) -> Option<u8> {
        Some(match kind {
            VERTEX | POLY_VERTEX => 0,
            LINE | POLY_LINE | QUADRATIC_EDGE => 1,
            TRIANGLE | TRIANGLE_STRIP | POLYGON | PIXEL | QUAD | QUADRATIC_TRIANGLE
            | QUADRATIC_QUAD | BIQUADRATIC_QUAD => 2,
            TETRA
            | VOXEL
            | HEXAHEDRON
            | WEDGE
            | PYRAMID
            | QUADRATIC_TETRA
            | QUADRATIC_HEXAHEDRON
            | QUADRATIC_WEDGE
            | QUADRATIC_PYRAMID
            | TRIQUADRATIC_HEXAHEDRON
            | POLYHEDRON => 3,
            _ => return None,
        })
    }
}

/// A mesh and its data. The geometry is shared by every step; a step only carries values.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Dataset {
    pub points: Vec<[f64; 3]>,
    /// The VTK cell type of each cell (see [`cell`]).
    pub cell_types: Vec<u8>,
    /// `cell_offsets[i]..cell_offsets[i + 1]` indexes `connectivity` for cell `i`. Length: cells + 1, starting at 0.
    pub cell_offsets: Vec<usize>,
    /// Point ids of every cell, one after the other.
    pub connectivity: Vec<u32>,
    /// The faces of each [`cell::POLYHEDRON`] cell, by cell index: one list of point ids per face, in order
    /// around the face. Empty when the mesh has no polyhedra.
    pub polyhedra: std::collections::BTreeMap<u32, Vec<Vec<u32>>>,
    /// At least one. A file without time information is one step at time 0.
    pub steps: Vec<Step>,
}

/// The values of one time step (or load step, or mode).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Step {
    pub time: f64,
    /// One value tuple per point.
    pub point_data: Vec<Array>,
    /// One value tuple per cell.
    pub cell_data: Vec<Array>,
}

/// A named array of tuples: `values.len() == count * components`, tuple `i` at `values[i * components..]`.
///
/// Conventions for `components`: 1 is a scalar, 3 a vector (x, y, z), 6 a symmetric tensor in VTK's order (xx, yy,
/// zz, xy, yz, xz) and 9 a full tensor row by row. Readers convert their engine's order to these.
#[derive(Debug, Clone, PartialEq)]
pub struct Array {
    pub name: String,
    pub components: usize,
    pub values: Vec<f64>,
}

impl Array {
    pub fn new(name: impl Into<String>, components: usize, values: Vec<f64>) -> Self {
        Self {
            name: name.into(),
            components,
            values,
        }
    }

    /// The number of tuples.
    pub fn len(&self) -> usize {
        self.values.len().checked_div(self.components).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Tuple `i`.
    pub fn tuple(&self, i: usize) -> &[f64] {
        &self.values[i * self.components..(i + 1) * self.components]
    }
}

impl Dataset {
    pub fn cell_count(&self) -> usize {
        self.cell_types.len()
    }

    /// The point ids of cell `i`.
    pub fn cell(&self, i: usize) -> &[u32] {
        &self.connectivity[self.cell_offsets[i]..self.cell_offsets[i + 1]]
    }

    /// Checks the invariants every reader must guarantee: offsets that fit the connectivity, point ids in range,
    /// at least one step, and every array sized to its points or cells. Readers call this before returning, so a
    /// broken file fails with a message instead of a panic later.
    pub fn validate(&self) -> Result<(), ResultError> {
        let bad = |m: String| Err(ResultError::Invalid(m));
        if self.cell_offsets.len() != self.cell_types.len() + 1
            || self.cell_offsets.first() != Some(&0)
        {
            return bad(format!(
                "{} cell types but {} offsets (need one more than the cells, starting at 0)",
                self.cell_types.len(),
                self.cell_offsets.len()
            ));
        }
        if self.cell_offsets.windows(2).any(|w| w[0] > w[1])
            || self.cell_offsets.last() != Some(&self.connectivity.len())
        {
            return bad("the cell offsets do not match the connectivity".into());
        }
        let n = self.points.len();
        if let Some(id) = self.connectivity.iter().find(|&&id| id as usize >= n) {
            return bad(format!(
                "a cell uses point {id}, but there are only {n} points"
            ));
        }
        for (&c, faces) in &self.polyhedra {
            if self.cell_types.get(c as usize) != Some(&cell::POLYHEDRON) {
                return bad(format!(
                    "faces are given for cell {c}, which is not a polyhedron"
                ));
            }
            if let Some(id) = faces.iter().flatten().find(|&&id| id as usize >= n) {
                return bad(format!(
                    "a face of cell {c} uses point {id}, but there are only {n} points"
                ));
            }
        }
        if self.steps.is_empty() {
            return bad("no time step".into());
        }
        for step in &self.steps {
            for (arrays, count, what) in [
                (&step.point_data, n, "points"),
                (&step.cell_data, self.cell_count(), "cells"),
            ] {
                for a in arrays {
                    if a.components == 0 || a.values.len() != count * a.components {
                        return bad(format!(
                            "array `{}` has {} values for {count} {what} with {} components",
                            a.name,
                            a.values.len(),
                            a.components
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// The point array called `name` in `step`, if there is one.
    pub fn point_array(&self, step: usize, name: &str) -> Option<&Array> {
        self.steps
            .get(step)?
            .point_data
            .iter()
            .find(|a| a.name == name)
    }

    /// The cell array called `name` in `step`, if there is one.
    pub fn cell_array(&self, step: usize, name: &str) -> Option<&Array> {
        self.steps
            .get(step)?
            .cell_data
            .iter()
            .find(|a| a.name == name)
    }

    /// The names of every array in the first step, points first, for error messages that list what exists.
    pub fn array_names(&self) -> Vec<String> {
        self.steps
            .first()
            .map(|s| {
                s.point_data
                    .iter()
                    .chain(&s.cell_data)
                    .map(|a| format!("{} ({})", a.name, a.components))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Joins datasets that share one mesh into one with all their steps, in order. Used for time series stored one
    /// file per step (`.pvd`, `.series`). Fails if the meshes differ in their point or cell count.
    pub fn concat_steps(mut parts: Vec<Dataset>) -> Result<Dataset, ResultError> {
        if parts.is_empty() {
            return Err(ResultError::Invalid("the series lists no files".into()));
        }
        let mut first = parts.remove(0);
        for (i, p) in parts.into_iter().enumerate() {
            if p.points.len() != first.points.len() || p.cell_types.len() != first.cell_types.len()
            {
                return Err(ResultError::Invalid(format!(
                    "step {} has {} points and {} cells, but the first step has {} and {}: a series must keep \
                     one mesh",
                    i + 1,
                    p.points.len(),
                    p.cell_types.len(),
                    first.points.len(),
                    first.cell_types.len()
                )));
            }
            first.steps.extend(p.steps);
        }
        Ok(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tet() -> Dataset {
        Dataset {
            points: vec![[0., 0., 0.], [1., 0., 0.], [0., 1., 0.], [0., 0., 1.]],
            cell_types: vec![cell::TETRA],
            cell_offsets: vec![0, 4],
            connectivity: vec![0, 1, 2, 3],
            polyhedra: Default::default(),
            steps: vec![Step {
                time: 0.0,
                point_data: vec![Array::new("T", 1, vec![1., 2., 3., 4.])],
                cell_data: vec![],
            }],
        }
    }

    #[test]
    fn a_valid_tet_passes_and_broken_ones_say_why() {
        assert!(tet().validate().is_ok());
        let mut d = tet();
        d.connectivity[3] = 9;
        assert!(d.validate().unwrap_err().to_string().contains("point 9"));
        let mut d = tet();
        d.steps[0].point_data[0].values.pop();
        assert!(d.validate().unwrap_err().to_string().contains("`T`"));
        let mut d = tet();
        d.steps.clear();
        assert!(d.validate().is_err());
    }

    #[test]
    fn series_join_steps_and_refuse_a_changed_mesh() {
        let mut b = tet();
        b.steps[0].time = 1.0;
        let joined = Dataset::concat_steps(vec![tet(), b]).unwrap();
        assert_eq!(joined.steps.len(), 2);
        assert_eq!(joined.steps[1].time, 1.0);
        let mut c = tet();
        c.points.push([2., 2., 2.]);
        assert!(Dataset::concat_steps(vec![tet(), c]).is_err());
    }
}
