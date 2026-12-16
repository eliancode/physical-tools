//! Mesh operations: the outer surface of a volume mesh, the line cells, averaging cell values to points, and turning
//! vectors and tensors into the scalar the card colours by.

use std::collections::{HashMap, VecDeque};

use crate::{Array, Dataset, ResultError, cell};

/// Triangles on the outside of the mesh, as point ids of the dataset.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Surface {
    /// Point ids of each triangle. Each one's normal points out of the cell it came from.
    pub triangles: Vec<[u32; 3]>,
    /// The cell each triangle came from.
    pub cells: Vec<u32>,
}

/// Faces of a tetrahedron, each listed so its normal points out (local corner numbers).
const TETRA_FACES: &[&[usize]] = &[&[0, 2, 1], &[0, 1, 3], &[1, 2, 3], &[2, 0, 3]];

/// Faces of a hexahedron, each listed so its normal points out (local corner numbers).
const HEX_FACES: &[&[usize]] = &[
    &[0, 3, 2, 1],
    &[4, 5, 6, 7],
    &[0, 1, 5, 4],
    &[1, 2, 6, 5],
    &[2, 3, 7, 6],
    &[3, 0, 4, 7],
];

/// Faces of a wedge (prism), each listed so its normal points out. The bottom triangle is 0, 1, 2 counter-clockwise
/// seen from above, with 3, 4, 5 above it, so the bottom and top faces are reversed from the bottom-up order.
const WEDGE_FACES: &[&[usize]] = &[
    &[0, 2, 1],
    &[3, 4, 5],
    &[0, 1, 4, 3],
    &[1, 2, 5, 4],
    &[2, 0, 3, 5],
];

/// Faces of a pyramid, each listed so its normal points out. The base is 0 to 3, the apex 4.
const PYRAMID_FACES: &[&[usize]] = &[
    &[0, 3, 2, 1],
    &[0, 1, 4],
    &[1, 2, 4],
    &[2, 3, 4],
    &[3, 0, 4],
];

/// The outer surface: every face of a 3D cell that no other cell shares, and every 2D cell as it is.
///
/// Only the corner nodes of a cell are used. A 2D cell is left out when a 3D cell has the same face, so a boundary
/// patch stored next to the volume is drawn once. Quads and polygons are split into triangles from their first
/// corner. The output follows the cell order.
pub fn boundary_surface(ds: &Dataset) -> Surface {
    let n = ds.cell_count();
    let solids = (0..n)
        .filter(|&i| cell::dimension(ds.cell_types[i]) == Some(3))
        .count();

    // How many 3D cells have each face.
    let mut counts: HashMap<FaceKey, u32> = HashMap::with_capacity(solids * 4);
    for i in 0..n {
        if cell::dimension(ds.cell_types[i]) == Some(3) {
            for_each_solid_face(ds, i, |ids| {
                *counts.entry(face_key(ids)).or_insert(0) += 1;
            });
        }
    }

    let mut out = Surface::default();
    for i in 0..n {
        let id = i as u32;
        match cell::dimension(ds.cell_types[i]) {
            Some(3) => for_each_solid_face(ds, i, |ids| {
                if counts.get(&face_key(ids)) == Some(&1) {
                    push_fan(ids, id, &mut out);
                }
            }),
            Some(2) => push_face_cell(ds, i, &counts, &mut out),
            _ => {}
        }
    }
    out
}

/// The key of a face: its corner ids sorted, so the same face gives the same key from either side.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FaceKey {
    /// Up to four corners, padded with `u32::MAX`, which no point id can be.
    Small([u32; 4]),
    /// Polygon faces with more corners.
    Large(Vec<u32>),
}

fn face_key(ids: &[u32]) -> FaceKey {
    if ids.len() <= 4 {
        let mut k = [u32::MAX; 4];
        k[..ids.len()].copy_from_slice(ids);
        k[..ids.len()].sort_unstable();
        FaceKey::Small(k)
    } else {
        let mut v = ids.to_vec();
        v.sort_unstable();
        FaceKey::Large(v)
    }
}

/// Calls `f` with each face of the 3D cell `i`, its corners in the order that points the normal out. A polyhedron
/// gives the faces it has, which may face either way.
fn for_each_solid_face(ds: &Dataset, i: usize, mut f: impl FnMut(&[u32])) {
    let kind = ds.cell_types[i];
    if kind == cell::POLYHEDRON {
        if let Some(faces) = ds.polyhedra.get(&(i as u32)) {
            for face in faces {
                f(face.as_slice());
            }
        }
        return;
    }
    let (table, n) = match kind {
        cell::TETRA | cell::QUADRATIC_TETRA => (TETRA_FACES, 4),
        cell::VOXEL
        | cell::HEXAHEDRON
        | cell::QUADRATIC_HEXAHEDRON
        | cell::TRIQUADRATIC_HEXAHEDRON => (HEX_FACES, 8),
        cell::WEDGE | cell::QUADRATIC_WEDGE => (WEDGE_FACES, 6),
        cell::PYRAMID | cell::QUADRATIC_PYRAMID => (PYRAMID_FACES, 5),
        _ => return,
    };
    let c = ds.cell(i);
    if c.len() < n {
        return;
    }
    let mut v = [0u32; 8];
    v[..n].copy_from_slice(&c[..n]);
    // VTK's voxel numbers its corners in a different order from the hexahedron.
    if kind == cell::VOXEL {
        v = [v[0], v[1], v[3], v[2], v[4], v[5], v[7], v[6]];
    }
    for face in table {
        let mut ids = [0u32; 4];
        for (k, &l) in face.iter().enumerate() {
            ids[k] = v[l];
        }
        f(&ids[..face.len()]);
    }
}

/// Adds a 2D cell to the surface, unless a 3D cell has the same face. A triangle strip is checked triangle by
/// triangle, since its triangles are its faces.
fn push_face_cell(ds: &Dataset, i: usize, counts: &HashMap<FaceKey, u32>, out: &mut Surface) {
    let kind = ds.cell_types[i];
    let c = ds.cell(i);
    let id = i as u32;
    if kind == cell::TRIANGLE_STRIP {
        for k in 0..c.len().saturating_sub(2) {
            let t = if k % 2 == 0 {
                [c[k], c[k + 1], c[k + 2]]
            } else {
                [c[k + 1], c[k], c[k + 2]]
            };
            if !counts.contains_key(&face_key(&t)) {
                push_triangle(t, id, out);
            }
        }
        return;
    }
    // A pixel's corners are numbered like a quad's, except the last two are swapped.
    let pixel: [u32; 4] = if c.len() >= 4 {
        [c[0], c[1], c[3], c[2]]
    } else {
        [0; 4]
    };
    let ids: &[u32] = match kind {
        cell::TRIANGLE | cell::QUADRATIC_TRIANGLE if c.len() >= 3 => &c[..3],
        cell::QUAD | cell::QUADRATIC_QUAD | cell::BIQUADRATIC_QUAD if c.len() >= 4 => &c[..4],
        cell::PIXEL if c.len() >= 4 => &pixel,
        cell::POLYGON => c,
        _ => return,
    };
    if counts.contains_key(&face_key(ids)) {
        return;
    }
    push_fan(ids, id, out);
}

/// Adds the fan of triangles from the first corner of a face.
fn push_fan(ids: &[u32], cell: u32, out: &mut Surface) {
    for k in 1..ids.len().saturating_sub(1) {
        push_triangle([ids[0], ids[k], ids[k + 1]], cell, out);
    }
}

/// Adds one triangle, unless it repeats a point id.
fn push_triangle(t: [u32; 3], cell: u32, out: &mut Surface) {
    if t[0] != t[1] && t[1] != t[2] && t[0] != t[2] {
        out.triangles.push(t);
        out.cells.push(cell);
    }
}

/// The polylines of the line cells (line, poly line, quadratic edge), as point ids.
///
/// A line's ends are joined to another line's end when exactly two line ends meet at that point. Points where three
/// or more lines meet, and points where a line only passes through, end the polyline.
pub fn line_strips(ds: &Dataset) -> Vec<Vec<u32>> {
    let mut lines: Vec<Vec<u32>> = Vec::new();
    for i in 0..ds.cell_count() {
        let c = ds.cell(i);
        match ds.cell_types[i] {
            cell::LINE | cell::QUADRATIC_EDGE if c.len() >= 2 => lines.push(c[..2].to_vec()),
            cell::POLY_LINE if c.len() >= 2 => lines.push(c.to_vec()),
            _ => {}
        }
    }
    join_lines(lines)
}

/// Joins polylines end to end. Lines are taken in order, so the result does not depend on the hash map.
fn join_lines(lines: Vec<Vec<u32>>) -> Vec<Vec<u32>> {
    // The lines that have an end at each point.
    let mut ends: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, l) in lines.iter().enumerate() {
        ends.entry(l[0]).or_default().push(i);
        ends.entry(l[l.len() - 1]).or_default().push(i);
    }
    // The unused line that continues at `p`, if exactly two line ends meet there.
    let partner = |p: u32, used: &[bool]| -> Option<usize> {
        let at = ends.get(&p)?;
        if at.len() != 2 {
            return None;
        }
        at.iter().copied().find(|&j| !used[j])
    };

    let mut used = vec![false; lines.len()];
    let mut out = Vec::new();
    for i in 0..lines.len() {
        if used[i] {
            continue;
        }
        used[i] = true;
        let mut chain: VecDeque<u32> = lines[i].iter().copied().collect();
        while let Some(j) = partner(*chain.back().unwrap_or(&0), &used) {
            used[j] = true;
            let tail = *chain.back().unwrap_or(&0);
            chain.extend(oriented_from(&lines[j], tail).into_iter().skip(1));
        }
        while let Some(j) = partner(*chain.front().unwrap_or(&0), &used) {
            used[j] = true;
            let head = *chain.front().unwrap_or(&0);
            for p in oriented_from(&lines[j], head).into_iter().skip(1) {
                chain.push_front(p);
            }
        }
        out.push(Vec::from(chain));
    }
    out
}

/// The line as a list that starts at its end `p`.
fn oriented_from(line: &[u32], p: u32) -> Vec<u32> {
    if line[0] == p {
        line.to_vec()
    } else {
        line.iter().rev().copied().collect()
    }
}

/// The point values of a cell array: each point gets the mean of the cells that use it.
///
/// A cell uses all of its nodes, mid-side nodes included. NaN values are left out of the mean, so a point whose
/// cells are all NaN, or that no cell uses, gets NaN.
pub fn cell_to_point(ds: &Dataset, a: &Array) -> Array {
    let comp = a.components;
    let np = ds.points.len();
    let mut sum = vec![0.0; np * comp];
    let mut count = vec![0u32; np * comp];
    for i in 0..ds.cell_count().min(a.len()) {
        let vals = a.tuple(i);
        for &p in ds.cell(i) {
            let base = p as usize * comp;
            for (k, &v) in vals.iter().enumerate() {
                if !v.is_nan() {
                    sum[base + k] += v;
                    count[base + k] += 1;
                }
            }
        }
    }
    let values = sum
        .iter()
        .zip(&count)
        .map(|(&s, &n)| if n == 0 { f64::NAN } else { s / n as f64 })
        .collect();
    Array::new(a.name.clone(), comp, values)
}

/// Which scalar to take from an array's tuples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    /// A scalar as it is, a vector's magnitude, a tensor's von Mises value. Other sizes are an error.
    Auto,
    /// The length of a tuple: the square root of the sum of its squares.
    Magnitude,
    /// One component by index: x, y, z of a vector are 0, 1, 2; a symmetric tensor is xx, yy, zz, xy, yz, xz.
    Index(usize),
    /// The von Mises stress of a symmetric tensor (6 components) or of a full tensor (9, its symmetric part).
    VonMises,
    /// The largest eigenvalue of a symmetric tensor (6 or 9 components).
    MaxPrincipal,
    /// The smallest eigenvalue of a symmetric tensor (6 or 9 components).
    MinPrincipal,
}

/// One scalar per tuple of `a`.
///
/// Fails with a request error when the component does not fit the array, such as an index past the last component
/// or von Mises of a vector. NaN values give NaN.
pub fn scalar(a: &Array, c: Component) -> Result<Vec<f64>, ResultError> {
    let comp = a.components;
    match c {
        Component::Auto => match comp {
            1 => Ok(a.values.clone()),
            3 => Ok(magnitude(a)),
            6 | 9 => von_mises(a),
            _ => Err(ResultError::Request(format!(
                "`{}` has {comp} components, so pick one with `Index(i)` or `Magnitude`",
                a.name
            ))),
        },
        Component::Magnitude => Ok(magnitude(a)),
        Component::Index(i) => {
            if i >= comp {
                return Err(ResultError::Request(format!(
                    "`{}` has {comp} components, so component {i} does not exist",
                    a.name
                )));
            }
            Ok((0..a.len()).map(|t| a.values[t * comp + i]).collect())
        }
        Component::VonMises => {
            check_tensor(a)?;
            von_mises(a)
        }
        Component::MaxPrincipal | Component::MinPrincipal => {
            check_tensor(a)?;
            let max = c == Component::MaxPrincipal;
            Ok((0..a.len())
                .map(|t| {
                    let (hi, lo) = principal(&sym(a.tuple(t)));
                    if max { hi } else { lo }
                })
                .collect())
        }
    }
}

/// Fails unless the array is a symmetric or full tensor (6 or 9 components).
fn check_tensor(a: &Array) -> Result<(), ResultError> {
    match a.components {
        6 | 9 => Ok(()),
        comp => Err(ResultError::Request(format!(
            "`{}` has {comp} components, but this needs a symmetric tensor (6 components) or a full tensor (9)",
            a.name
        ))),
    }
}

fn magnitude(a: &Array) -> Vec<f64> {
    (0..a.len())
        .map(|t| a.tuple(t).iter().map(|v| v * v).sum::<f64>().sqrt())
        .collect()
}

fn von_mises(a: &Array) -> Result<Vec<f64>, ResultError> {
    check_tensor(a)?;
    Ok((0..a.len())
        .map(|t| von_mises_sym(&sym(a.tuple(t))))
        .collect())
}

/// The symmetric part of a tensor of 6 or 9 components, as xx, yy, zz, xy, yz, xz.
fn sym(t: &[f64]) -> [f64; 6] {
    if t.len() == 9 {
        [
            t[0],
            t[4],
            t[8],
            (t[1] + t[3]) / 2.0,
            (t[5] + t[7]) / 2.0,
            (t[2] + t[6]) / 2.0,
        ]
    } else {
        [t[0], t[1], t[2], t[3], t[4], t[5]]
    }
}

/// The von Mises stress of a symmetric tensor (xx, yy, zz, xy, yz, xz).
fn von_mises_sym(s: &[f64; 6]) -> f64 {
    let [xx, yy, zz, xy, yz, xz] = *s;
    (0.5 * ((xx - yy).powi(2) + (yy - zz).powi(2) + (zz - xx).powi(2))
        + 3.0 * (xy * xy + yz * yz + xz * xz))
        .sqrt()
}

/// The largest and smallest eigenvalues of a symmetric tensor (xx, yy, zz, xy, yz, xz), by the closed form for a
/// symmetric 3x3 matrix (Smith, 1961).
pub fn principal(s: &[f64; 6]) -> (f64, f64) {
    if s.iter().any(|v| v.is_nan()) {
        return (f64::NAN, f64::NAN);
    }
    let [xx, yy, zz, xy, yz, xz] = *s;
    let q = (xx + yy + zz) / 3.0;
    let p1 = xy * xy + xz * xz + yz * yz;
    if p1 == 0.0 {
        // Diagonal: the eigenvalues are the diagonal entries.
        return (xx.max(yy).max(zz), xx.min(yy).min(zz));
    }
    let p2 = (xx - q).powi(2) + (yy - q).powi(2) + (zz - q).powi(2) + 2.0 * p1;
    let p = (p2 / 6.0).sqrt();
    // B = (A - q I) / p, symmetric.
    let (b00, b11, b22) = ((xx - q) / p, (yy - q) / p, (zz - q) / p);
    let (b01, b12, b02) = (xy / p, yz / p, xz / p);
    let det = b00 * (b11 * b22 - b12 * b12) - b01 * (b01 * b22 - b12 * b02)
        + b02 * (b01 * b12 - b11 * b02);
    let r = (det / 2.0).clamp(-1.0, 1.0);
    let phi = r.acos() / 3.0;
    let hi = q + 2.0 * p * phi.cos();
    let lo = q + 2.0 * p * (phi + 2.0 * std::f64::consts::PI / 3.0).cos();
    (hi, lo)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataset::Step;
    use std::collections::BTreeMap;

    /// A mesh from points and (type, point ids) cells. No data.
    fn mesh(points: &[[f64; 3]], cells: &[(u8, Vec<u32>)]) -> Dataset {
        let mut ds = Dataset {
            points: points.to_vec(),
            cell_offsets: vec![0],
            steps: vec![Step {
                time: 0.0,
                point_data: vec![],
                cell_data: vec![],
            }],
            ..Default::default()
        };
        for (kind, ids) in cells {
            ds.cell_types.push(*kind);
            ds.connectivity.extend_from_slice(ids);
            ds.cell_offsets.push(ds.connectivity.len());
        }
        ds
    }

    /// The unit cube's eight corners, numbered as a hexahedron.
    const CUBE: [[f64; 3]; 8] = [
        [0., 0., 0.],
        [1., 0., 0.],
        [1., 1., 0.],
        [0., 1., 0.],
        [0., 0., 1.],
        [1., 0., 1.],
        [1., 1., 1.],
        [0., 1., 1.],
    ];

    fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
        [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
    }

    fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    }

    fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
        a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
    }

    fn total_area(ds: &Dataset, s: &Surface) -> f64 {
        s.triangles
            .iter()
            .map(|t| {
                let [a, b, c] = t.map(|p| ds.points[p as usize]);
                0.5 * dot(cross(sub(b, a), sub(c, a)), cross(sub(b, a), sub(c, a))).sqrt()
            })
            .sum()
    }

    /// Every triangle's normal points away from the centre of the cell it came from.
    fn assert_outward(ds: &Dataset, s: &Surface) {
        for (t, &c) in s.triangles.iter().zip(&s.cells) {
            let [a, b, d] = t.map(|p| ds.points[p as usize]);
            let normal = cross(sub(b, a), sub(d, a));
            let corners = &ds.cell(c as usize)[..cell::corners(ds.cell_types[c as usize]).unwrap()];
            let mut centre = [0.0; 3];
            for &p in corners {
                for (k, c) in centre.iter_mut().enumerate() {
                    *c += ds.points[p as usize][k] / corners.len() as f64;
                }
            }
            let tri_centre = [
                (a[0] + b[0] + d[0]) / 3.0,
                (a[1] + b[1] + d[1]) / 3.0,
                (a[2] + b[2] + d[2]) / 3.0,
            ];
            assert!(
                dot(normal, sub(tri_centre, centre)) > 0.0,
                "triangle {t:?} of cell {c} points inward"
            );
        }
    }

    #[test]
    fn unit_cube_hex_gives_twelve_outward_triangles() {
        let ds = mesh(&CUBE, &[(cell::HEXAHEDRON, (0..8).collect())]);
        let s = boundary_surface(&ds);
        assert_eq!(s.triangles.len(), 12);
        assert_eq!(s.cells, vec![0; 12]);
        assert_outward(&ds, &s);
        assert!((total_area(&ds, &s) - 6.0).abs() < 1e-12);
    }

    #[test]
    fn two_hexes_sharing_a_face_hide_it() {
        let mut points = CUBE.to_vec();
        points.extend([[2., 0., 0.], [2., 1., 0.], [2., 0., 1.], [2., 1., 1.]]);
        // The second cube's corners, with its left face shared with the first cube (points 1, 2, 5, 6).
        let second = vec![1, 8, 9, 2, 5, 10, 11, 6];
        let ds = mesh(
            &points,
            &[
                (cell::HEXAHEDRON, (0..8).collect()),
                (cell::HEXAHEDRON, second),
            ],
        );
        let s = boundary_surface(&ds);
        assert_eq!(s.triangles.len(), 20);
        assert!(
            s.triangles
                .iter()
                .all(|t| !t.iter().all(|&p| points[p as usize][0] == 1.0)),
            "the shared face at x = 1 is drawn"
        );
        assert_outward(&ds, &s);
        assert!((total_area(&ds, &s) - 10.0).abs() < 1e-12);
    }

    #[test]
    fn six_tets_split_a_cube_into_a_closed_surface() {
        // Points numbered x + 2y + 4z.
        let points: Vec<[f64; 3]> = (0..8)
            .map(|k| [(k & 1) as f64, ((k >> 1) & 1) as f64, ((k >> 2) & 1) as f64])
            .collect();
        let id = |x: u32, y: u32, z: u32| x + 2 * y + 4 * z;
        let mut tets = Vec::new();
        for perm in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut v = [0u32; 3];
            let mut at = [0u32; 3];
            for (step, &axis) in perm.iter().enumerate() {
                at[axis] = 1;
                v[step] = id(at[0], at[1], at[2]);
            }
            let mut ids = vec![id(0, 0, 0), v[0], v[1], id(1, 1, 1)];
            // VTK tetrahedra have positive volume; swap two corners when the order is negative.
            let [a, b, c, d] = [0, 1, 2, 3].map(|k| points[ids[k] as usize]);
            if dot(cross(sub(b, a), sub(c, a)), sub(d, a)) < 0.0 {
                ids.swap(1, 2);
            }
            tets.push((cell::TETRA, ids));
        }
        let ds = mesh(&points, &tets);
        let s = boundary_surface(&ds);
        assert!(!s.triangles.is_empty());
        assert_outward(&ds, &s);
        assert!((total_area(&ds, &s) - 6.0).abs() < 1e-12);
    }

    #[test]
    fn a_tet_has_four_outward_faces() {
        let points = [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
        let ds = mesh(&points, &[(cell::TETRA, vec![0, 1, 2, 3])]);
        let s = boundary_surface(&ds);
        assert_eq!(s.triangles.len(), 4);
        assert_outward(&ds, &s);
    }

    #[test]
    fn wedge_alone_has_eight_outward_triangles() {
        let points = [
            [0., 0., 0.],
            [1., 0., 0.],
            [0., 1., 0.],
            [0., 0., 1.],
            [1., 0., 1.],
            [0., 1., 1.],
        ];
        let ds = mesh(&points, &[(cell::WEDGE, (0..6).collect())]);
        let s = boundary_surface(&ds);
        assert_eq!(s.triangles.len(), 8);
        assert_outward(&ds, &s);
        // Two half-squares, two unit squares and a diagonal rectangle of width sqrt(2).
        let expected = 1.0 + 2.0 + 2f64.sqrt();
        assert!((total_area(&ds, &s) - expected).abs() < 1e-12);
    }

    #[test]
    fn pyramid_alone_has_six_outward_triangles() {
        let points = [
            [0., 0., 0.],
            [1., 0., 0.],
            [1., 1., 0.],
            [0., 1., 0.],
            [0.5, 0.5, 1.],
        ];
        let ds = mesh(&points, &[(cell::PYRAMID, (0..5).collect())]);
        let s = boundary_surface(&ds);
        assert_eq!(s.triangles.len(), 6);
        assert_outward(&ds, &s);
    }

    #[test]
    fn quadratic_tet_behaves_like_a_tet() {
        let mut points = vec![[0., 0., 0.], [1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
        // Mid-side nodes of the six edges: (0,1), (1,2), (0,2), (0,3), (1,3), (2,3).
        for (a, b) in [(0, 1), (1, 2), (0, 2), (0, 3), (1, 3), (2, 3)] {
            let (p, q) = (points[a], points[b]);
            points.push([
                (p[0] + q[0]) / 2.0,
                (p[1] + q[1]) / 2.0,
                (p[2] + q[2]) / 2.0,
            ]);
        }
        let ds = mesh(&points, &[(cell::QUADRATIC_TETRA, (0..10).collect())]);
        let s = boundary_surface(&ds);
        assert_eq!(s.triangles.len(), 4);
        assert_outward(&ds, &s);
        let expected = 1.5 + 3f64.sqrt() / 2.0;
        assert!((total_area(&ds, &s) - expected).abs() < 1e-12);
    }

    #[test]
    fn a_duplicated_boundary_quad_is_not_drawn_twice() {
        let mut points = CUBE.to_vec();
        points.extend([[5., 0., 0.], [6., 0., 0.], [6., 1., 0.], [5., 1., 0.]]);
        let ds = mesh(
            &points,
            &[
                (cell::HEXAHEDRON, (0..8).collect()),
                // The bottom face of the cube, stored as a patch.
                (cell::QUAD, vec![0, 3, 2, 1]),
                // A patch on its own, which is drawn.
                (cell::QUAD, vec![8, 9, 10, 11]),
            ],
        );
        let s = boundary_surface(&ds);
        assert_eq!(s.triangles.len(), 14);
        assert!(
            s.cells.iter().all(|&c| c != 1),
            "the duplicated quad is drawn"
        );
        assert_eq!(s.cells.iter().filter(|&&c| c == 2).count(), 2);
    }

    #[test]
    fn polyhedron_cube_by_six_faces_gives_twelve_triangles() {
        let mut ds = mesh(&CUBE, &[(cell::POLYHEDRON, (0..8).collect())]);
        let mut faces: BTreeMap<u32, Vec<Vec<u32>>> = BTreeMap::new();
        faces.insert(
            0,
            vec![
                vec![0, 3, 2, 1],
                vec![4, 5, 6, 7],
                vec![0, 1, 5, 4],
                vec![1, 2, 6, 5],
                vec![2, 3, 7, 6],
                vec![3, 0, 4, 7],
            ],
        );
        ds.polyhedra = faces;
        let s = boundary_surface(&ds);
        assert_eq!(s.triangles.len(), 12);
        assert!((total_area(&ds, &s) - 6.0).abs() < 1e-12);
    }

    #[test]
    fn triangle_strip_alternates_orientation() {
        let points = [
            [0., 0., 0.],
            [1., 0., 0.],
            [0., 1., 0.],
            [1., 1., 0.],
            [0., 2., 0.],
        ];
        let ds = mesh(&points, &[(cell::TRIANGLE_STRIP, (0..5).collect())]);
        let s = boundary_surface(&ds);
        assert_eq!(s.triangles.len(), 3);
        for t in &s.triangles {
            let [a, b, c] = t.map(|p| points[p as usize]);
            assert!(
                dot(cross(sub(b, a), sub(c, a)), [0., 0., 1.]) > 0.0,
                "triangle {t:?} is not up"
            );
        }
    }

    #[test]
    fn line_strips_join_end_to_end() {
        let points = [[0., 0., 0.]; 7];
        let ds = mesh(
            &points,
            &[
                (cell::LINE, vec![0, 1]),
                (cell::LINE, vec![2, 1]),
                (cell::LINE, vec![2, 3]),
                (cell::LINE, vec![5, 6]),
            ],
        );
        assert_eq!(line_strips(&ds), vec![vec![0, 1, 2, 3], vec![5, 6]]);
    }

    #[test]
    fn a_junction_of_three_lines_is_not_joined() {
        let points = [[0., 0., 0.]; 4];
        let ds = mesh(
            &points,
            &[
                (cell::LINE, vec![0, 1]),
                (cell::LINE, vec![1, 2]),
                (cell::LINE, vec![1, 3]),
            ],
        );
        assert_eq!(line_strips(&ds), vec![vec![0, 1], vec![1, 2], vec![1, 3]]);
    }

    #[test]
    fn quadratic_edge_gives_its_corners() {
        let points = [[0., 0., 0.], [1., 0., 0.], [0.5, 0., 0.]];
        let ds = mesh(&points, &[(cell::QUADRATIC_EDGE, vec![0, 1, 2])]);
        assert_eq!(line_strips(&ds), vec![vec![0, 1]]);
    }

    #[test]
    fn cell_to_point_takes_means_and_skips_nan() {
        let points = [
            [0., 0., 0.],
            [1., 0., 0.],
            [2., 0., 0.],
            [3., 0., 0.],
            [4., 0., 0.],
        ];
        let ds = mesh(
            &points,
            &[(cell::LINE, vec![0, 1]), (cell::LINE, vec![1, 2])],
        );
        let a = Array::new("v", 2, vec![1.0, 10.0, 3.0, f64::NAN]);
        let p = cell_to_point(&ds, &a);
        assert_eq!(p.name, "v");
        assert_eq!(p.components, 2);
        assert_eq!(p.len(), 5);
        assert_eq!(p.tuple(0), &[1.0, 10.0]);
        // Point 1 is in both cells: the mean of 1 and 3, and of 10 and an ignored NaN.
        assert_eq!(p.tuple(1), &[2.0, 10.0]);
        assert_eq!(p.tuple(2)[0], 3.0);
        assert!(p.tuple(2)[1].is_nan());
        assert!(p.tuple(3).iter().all(|v| v.is_nan()), "unused point");
        assert!(p.tuple(4).iter().all(|v| v.is_nan()), "unused point");
    }

    #[test]
    fn cell_to_point_counts_mid_side_nodes() {
        let points = [[0., 0., 0.], [1., 0., 0.], [0.5, 0., 0.]];
        let ds = mesh(&points, &[(cell::QUADRATIC_EDGE, vec![0, 1, 2])]);
        let p = cell_to_point(&ds, &Array::new("t", 1, vec![6.0]));
        assert_eq!(p.values, vec![6.0, 6.0, 6.0]);
    }

    #[test]
    fn von_mises_of_uniaxial_and_pure_shear() {
        let uniaxial = Array::new("s", 6, vec![-150.0, 0., 0., 0., 0., 0.]);
        let v = scalar(&uniaxial, Component::Auto).unwrap();
        assert!((v[0] - 150.0).abs() < 1e-12);
        let shear = Array::new("s", 6, vec![0., 0., 0., 10., 0., 0.]);
        let v = scalar(&shear, Component::VonMises).unwrap();
        assert!((v[0] - 3f64.sqrt() * 10.0).abs() < 1e-12);
    }

    #[test]
    fn nine_components_use_the_symmetric_part() {
        // xy = 10 and yx = 0 gives a symmetric shear of 5.
        let a = Array::new("s", 9, vec![0., 10., 0., 0., 0., 0., 0., 0., 0.]);
        let v = scalar(&a, Component::Auto).unwrap();
        assert!((v[0] - 3f64.sqrt() * 5.0).abs() < 1e-12);
    }

    /// Rotates a diagonal matrix: R * diag(d) * R^T, as a full row-major 3x3.
    fn rotated(d: [f64; 3]) -> [f64; 9] {
        let (a, b) = (0.7f64, 1.1f64);
        // Rz(a) * Rx(b)
        let rz = [
            [a.cos(), -a.sin(), 0.0],
            [a.sin(), a.cos(), 0.0],
            [0.0, 0.0, 1.0],
        ];
        let rx = [
            [1.0, 0.0, 0.0],
            [0.0, b.cos(), -b.sin()],
            [0.0, b.sin(), b.cos()],
        ];
        let mut r = [[0.0; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                r[i][j] = (0..3).map(|k| rz[i][k] * rx[k][j]).sum();
            }
        }
        let mut m = [0.0; 9];
        for i in 0..3 {
            for j in 0..3 {
                m[i * 3 + j] = (0..3).map(|k| r[i][k] * d[k] * r[j][k]).sum();
            }
        }
        m
    }

    #[test]
    fn principal_values_of_a_rotated_diagonal() {
        let m = rotated([3.0, 1.0, 2.0]);
        let full = Array::new("s", 9, m.to_vec());
        let hi = scalar(&full, Component::MaxPrincipal).unwrap()[0];
        let lo = scalar(&full, Component::MinPrincipal).unwrap()[0];
        assert!((hi - 3.0).abs() < 1e-9, "max {hi}");
        assert!((lo - 1.0).abs() < 1e-9, "min {lo}");

        // The same matrix as a symmetric tensor: xx, yy, zz, xy, yz, xz.
        let sym6 = Array::new("s", 6, vec![m[0], m[4], m[8], m[1], m[5], m[2]]);
        let hi = scalar(&sym6, Component::MaxPrincipal).unwrap()[0];
        let lo = scalar(&sym6, Component::MinPrincipal).unwrap()[0];
        assert!((hi - 3.0).abs() < 1e-9);
        assert!((lo - 1.0).abs() < 1e-9);
    }

    #[test]
    fn principal_values_of_a_diagonal_tensor() {
        let a = Array::new("s", 6, vec![2.0, 5.0, -1.0, 0.0, 0.0, 0.0]);
        assert_eq!(scalar(&a, Component::MaxPrincipal).unwrap(), vec![5.0]);
        assert_eq!(scalar(&a, Component::MinPrincipal).unwrap(), vec![-1.0]);
    }

    #[test]
    fn vectors_give_magnitude_and_components() {
        let v = Array::new("u", 3, vec![3.0, 4.0, 0.0, 0.0, 0.0, 2.0]);
        assert_eq!(scalar(&v, Component::Magnitude).unwrap(), vec![5.0, 2.0]);
        assert_eq!(scalar(&v, Component::Auto).unwrap(), vec![5.0, 2.0]);
        assert_eq!(scalar(&v, Component::Index(1)).unwrap(), vec![4.0, 0.0]);
    }

    #[test]
    fn bad_components_are_request_errors() {
        let v = Array::new("u", 3, vec![1.0, 2.0, 3.0]);
        assert!(matches!(
            scalar(&v, Component::Index(3)),
            Err(ResultError::Request(m)) if m.contains("`u`") && m.contains("3 components")
        ));
        let two = Array::new("w", 2, vec![1.0, 2.0]);
        assert!(matches!(
            scalar(&two, Component::Auto),
            Err(ResultError::Request(m)) if m.contains("2 components") && m.contains("Index(i)")
        ));
        assert!(matches!(
            scalar(&v, Component::VonMises),
            Err(ResultError::Request(_))
        ));
        assert!(matches!(
            scalar(&v, Component::MaxPrincipal),
            Err(ResultError::Request(_))
        ));
    }

    #[test]
    fn nan_in_gives_nan_out() {
        let t = Array::new("s", 6, vec![f64::NAN, 1.0, 2.0, 3.0, 4.0, 5.0]);
        assert!(scalar(&t, Component::Auto).unwrap()[0].is_nan());
        assert!(scalar(&t, Component::MaxPrincipal).unwrap()[0].is_nan());
        assert!(scalar(&t, Component::MinPrincipal).unwrap()[0].is_nan());
        let d = Array::new("s", 6, vec![f64::NAN, 0.0, 0.0, 0.0, 0.0, 0.0]);
        assert!(scalar(&d, Component::MaxPrincipal).unwrap()[0].is_nan());
    }
}
