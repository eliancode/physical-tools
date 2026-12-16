//! Cuts through a volume mesh: section planes and streamlines, for the flow view.
//!
//! Both start from the same split of every 3D cell into tetrahedra over its corner nodes. A plane cut is marching
//! tetrahedra. Streamlines integrate through the tetrahedra, with the velocity interpolated linearly inside each one.

use crate::Dataset;
use crate::dataset::cell;
use std::collections::HashMap;

/// A plane through `origin` with normal `normal` (need not be unit length).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plane {
    /// A point on the plane.
    pub origin: [f64; 3],
    /// The plane's normal. The section's triangles face this way.
    pub normal: [f64; 3],
}

/// The cut of a plane through the 3D cells. Each vertex lies on an edge between two dataset points, so any point
/// array can be interpolated onto it: `value = (1 - t) * value[a] + t * value[b]`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Section {
    /// The position of each vertex.
    pub positions: Vec<[f64; 3]>,
    /// `(a, b, t)` per vertex: the edge it lies on (`a < b`, dataset point ids) and its place on that edge.
    pub interp: Vec<(u32, u32, f64)>,
    /// Triangles as vertex indices. Each one's normal points along the plane's normal.
    pub triangles: Vec<[u32; 3]>,
    /// 3D cells the cut could not use (polyhedra), so a section with holes can say why.
    pub skipped_cells: usize,
}

/// Cuts the 3D cells of `ds` with `plane`. 2D and 1D cells are ignored. A zero normal gives an empty section.
pub fn plane_section(ds: &Dataset, plane: Plane) -> Section {
    let len = norm(plane.normal);
    if !len.is_finite() || len == 0.0 {
        return Section::default();
    }
    let n = scale(plane.normal, 1.0 / len);
    let (tets, skipped) = tetrahedra(ds);
    let d: Vec<f64> = ds
        .points
        .iter()
        .map(|p| dot(sub(*p, plane.origin), n))
        .collect();
    let mut cuts = Cuts {
        points: &ds.points,
        d: &d,
        normal: n,
        edges: HashMap::new(),
        section: Section {
            skipped_cells: skipped,
            ..Section::default()
        },
    };
    for ids in &tets {
        let vals = ids.map(|i| d[i as usize]);
        if vals.iter().any(|v| !v.is_finite()) {
            continue;
        }
        let above = vals.map(|v| v >= 0.0);
        let count = above.iter().filter(|&&a| a).count();
        match count {
            1 | 3 => {
                // One corner on one side of the plane, three on the other: a single triangle.
                let lone_side = count == 1;
                let lone = (0..4).find(|&i| above[i] == lone_side).unwrap_or(0);
                let mut others = [0u32; 3];
                let mut k = 0;
                for (i, &id) in ids.iter().enumerate() {
                    if i != lone {
                        others[k] = id;
                        k += 1;
                    }
                }
                let tri = others.map(|o| cuts.vertex(ids[lone], o));
                cuts.push_triangle(tri);
            }
            2 => {
                // Two corners on each side: the cut is a quad, taken as two triangles.
                let a: Vec<u32> = (0..4).filter(|&i| above[i]).map(|i| ids[i]).collect();
                let b: Vec<u32> = (0..4).filter(|&i| !above[i]).map(|i| ids[i]).collect();
                let q0 = cuts.vertex(a[0], b[0]);
                let q1 = cuts.vertex(a[1], b[0]);
                let q2 = cuts.vertex(a[1], b[1]);
                let q3 = cuts.vertex(a[0], b[1]);
                cuts.push_triangle([q0, q1, q2]);
                cuts.push_triangle([q0, q2, q3]);
            }
            _ => {}
        }
    }
    cuts.section
}

/// Builds a [`Section`]: vertices are shared through `edges`, so the cut is one connected mesh.
struct Cuts<'a> {
    points: &'a [[f64; 3]],
    d: &'a [f64],
    normal: [f64; 3],
    edges: HashMap<(u32, u32), u32>,
    section: Section,
}

impl Cuts<'_> {
    /// The vertex where the edge between points `a` and `b` crosses the plane, made once per edge.
    fn vertex(&mut self, a: u32, b: u32) -> u32 {
        let (a, b) = if a < b { (a, b) } else { (b, a) };
        if let Some(&v) = self.edges.get(&(a, b)) {
            return v;
        }
        let (da, db) = (self.d[a as usize], self.d[b as usize]);
        let t = da / (da - db);
        let (pa, pb) = (self.points[a as usize], self.points[b as usize]);
        let pos = add(scale(pa, 1.0 - t), scale(pb, t));
        let v = self.section.positions.len() as u32;
        self.section.positions.push(pos);
        self.section.interp.push((a, b, t));
        self.edges.insert((a, b), v);
        v
    }

    /// Adds a triangle, turned to face the plane's normal. Triangles with no area are left out.
    fn push_triangle(&mut self, mut tri: [u32; 3]) {
        let p = tri.map(|i| self.section.positions[i as usize]);
        let cross = cross(sub(p[1], p[0]), sub(p[2], p[0]));
        let longest = [(p[1], p[0]), (p[2], p[1]), (p[0], p[2])]
            .iter()
            .map(|&(x, y)| dot(sub(x, y), sub(x, y)))
            .fold(0.0, f64::max);
        if dot(cross, cross) <= 1e-24 * longest * longest {
            return;
        }
        if dot(cross, self.normal) < 0.0 {
            tri.swap(1, 2);
        }
        self.section.triangles.push(tri);
    }
}

/// Splits every 3D cell of `ds` into tetrahedra over its corner nodes. Returns the tetrahedra and the number of
/// polyhedra, which cannot be split this way and are left out.
fn tetrahedra(ds: &Dataset) -> (Vec<[u32; 4]>, usize) {
    let mut tets = Vec::new();
    let mut skipped = 0;
    for i in 0..ds.cell_count() {
        let kind = ds.cell_types[i];
        if kind == cell::POLYHEDRON {
            skipped += 1;
            continue;
        }
        if cell::dimension(kind) != Some(3) {
            continue;
        }
        let Some(n) = cell::corners(kind) else {
            continue;
        };
        let nodes = ds.cell(i);
        if nodes.len() < n {
            continue;
        }
        let c = &nodes[..n];
        match kind {
            cell::TETRA | cell::QUADRATIC_TETRA => tets.push([c[0], c[1], c[2], c[3]]),
            cell::HEXAHEDRON | cell::QUADRATIC_HEXAHEDRON | cell::TRIQUADRATIC_HEXAHEDRON => {
                push_hex(&mut tets, c)
            }
            cell::VOXEL => push_hex(&mut tets, &[c[0], c[1], c[3], c[2], c[4], c[5], c[7], c[6]]),
            cell::WEDGE | cell::QUADRATIC_WEDGE => tets.extend([
                [c[0], c[1], c[2], c[5]],
                [c[0], c[1], c[5], c[4]],
                [c[0], c[4], c[5], c[3]],
            ]),
            cell::PYRAMID | cell::QUADRATIC_PYRAMID => {
                tets.extend([[c[0], c[1], c[2], c[4]], [c[0], c[2], c[3], c[4]]])
            }
            _ => {}
        }
    }
    (tets, skipped)
}

/// The six tetrahedra of a hexahedron (VTK order), all around the diagonal 0-6.
const HEX_SPLIT: [[usize; 4]; 6] = [
    [0, 1, 2, 6],
    [0, 2, 3, 6],
    [0, 3, 7, 6],
    [0, 7, 4, 6],
    [0, 4, 5, 6],
    [0, 5, 1, 6],
];

/// Adds the six tetrahedra of the hexahedron with corners `c` (VTK order).
fn push_hex(tets: &mut Vec<[u32; 4]>, c: &[u32]) {
    tets.extend(HEX_SPLIT.iter().map(|t| t.map(|i| c[i])));
}

/// Where streamlines start and how far they go.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamOptions {
    /// The points the streamlines start from. A seed outside the mesh gives no streamline.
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
    /// The points in order along the flow. The seed is one of them.
    pub points: Vec<[f64; 3]>,
    /// Up to four `(point id, weight)` pairs per point, weights summing to 1.
    pub weights: Vec<Vec<(u32, f64)>>,
}

/// Streamlines of the point vector field `velocity` (one `[x, y, z]` per dataset point) from each seed. Returns
/// nothing when `velocity` does not match the points, or when the field is zero everywhere. Lines with fewer than
/// two points are left out.
pub fn streamlines(ds: &Dataset, velocity: &[[f64; 3]], opts: &StreamOptions) -> Vec<Streamline> {
    if velocity.len() != ds.points.len() || ds.points.is_empty() {
        return vec![];
    }
    let vmax = velocity.iter().map(|v| norm(*v)).fold(0.0, f64::max);
    if vmax <= 0.0 || !vmax.is_finite() {
        return vec![];
    }
    let field = Field::new(ds, velocity);
    // Below this speed the direction is undefined, so the trace stops.
    let floor = 1e-9 * vmax;
    let mut lines = Vec::new();
    for &seed in &opts.seeds {
        let mut hint = NONE;
        let Some(start) = field.locate(seed, &mut hint) else {
            continue;
        };
        let forward = field.trace(start, 1.0, opts, floor);
        let states: Vec<State> = if opts.both_directions {
            let backward = field.trace(start, -1.0, opts, floor);
            backward
                .into_iter()
                .rev()
                .chain(forward.into_iter().skip(1))
                .collect()
        } else {
            forward
        };
        if states.len() < 2 {
            continue;
        }
        lines.push(Streamline {
            points: states.iter().map(|s| s.x).collect(),
            weights: states.iter().map(|s| field.weights(s)).collect(),
        });
    }
    lines
}

/// `n` evenly spaced points from `a` to `b`, both included. `n == 1` gives the midpoint and `n == 0` none.
pub fn seeds_on_line(a: [f64; 3], b: [f64; 3], n: usize) -> Vec<[f64; 3]> {
    match n {
        0 => vec![],
        1 => vec![scale(add(a, b), 0.5)],
        _ => (0..n)
            .map(|i| add(a, scale(sub(b, a), i as f64 / (n - 1) as f64)))
            .collect(),
    }
}

/// No tetrahedron (a sentinel for "no hint").
const NONE: usize = usize::MAX;

/// Barycentric coordinates below this count as outside. They are dimensionless, so this is relative.
const INSIDE: f64 = -1e-9;

/// A tetrahedron with what point location and interpolation need.
struct Tet {
    /// The dataset points of the four corners.
    ids: [u32; 4],
    /// The position of corner 0.
    origin: [f64; 3],
    /// Rows of the inverse of the matrix whose columns are the edges from corner 0. Dotted with `p - origin`, they
    /// give the barycentric coordinates of corners 1 to 3.
    rows: [[f64; 3]; 3],
    /// The cube root of 6 times the volume: the local length that steps are measured in.
    size: f64,
}

impl Tet {
    /// The tetrahedron over `ids`, or `None` when it is flat (zero volume) and so cannot hold a point.
    fn new(points: &[[f64; 3]], ids: [u32; 4]) -> Option<Tet> {
        let p = ids.map(|i| points[i as usize]);
        let (e1, e2, e3) = (sub(p[1], p[0]), sub(p[2], p[0]), sub(p[3], p[0]));
        let (c23, c31, c12) = (cross(e2, e3), cross(e3, e1), cross(e1, e2));
        let det = dot(e1, c23);
        if det == 0.0 || !det.is_finite() {
            return None;
        }
        Some(Tet {
            ids,
            origin: p[0],
            rows: [
                scale(c23, 1.0 / det),
                scale(c31, 1.0 / det),
                scale(c12, 1.0 / det),
            ],
            size: det.abs().cbrt(),
        })
    }

    /// The barycentric coordinates of `p` in this tetrahedron, for corners 0 to 3, or `None` when `p` is outside.
    fn barycentric(&self, p: [f64; 3]) -> Option<[f64; 4]> {
        let w = sub(p, self.origin);
        let l1 = dot(self.rows[0], w);
        let l2 = dot(self.rows[1], w);
        let l3 = dot(self.rows[2], w);
        let l = [1.0 - l1 - l2 - l3, l1, l2, l3];
        l.iter().all(|&x| x >= INSIDE).then_some(l)
    }
}

/// A point in the mesh: where it is, which tetrahedron holds it and its barycentric coordinates there.
#[derive(Clone, Copy)]
struct State {
    x: [f64; 3],
    tet: usize,
    l: [f64; 4],
}

/// The mesh as the streamlines see it: its tetrahedra, a uniform grid that lists the tetrahedra in each grid cell,
/// and the velocity.
struct Field<'a> {
    points: &'a [[f64; 3]],
    velocity: &'a [[f64; 3]],
    tets: Vec<Tet>,
    /// The grid's lower corner and the reciprocal of its cell size, per axis.
    lo: [f64; 3],
    inv_cell: [f64; 3],
    /// Grid cells per axis.
    dims: [usize; 3],
    /// Grid cell `c` lists `items[start[c]..start[c + 1]]`, indices into `tets`.
    start: Vec<usize>,
    items: Vec<u32>,
}

impl<'a> Field<'a> {
    fn new(ds: &'a Dataset, velocity: &'a [[f64; 3]]) -> Self {
        let (ids, _) = tetrahedra(ds);
        let tets: Vec<Tet> = ids
            .into_iter()
            .filter_map(|t| Tet::new(&ds.points, t))
            .collect();

        let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for p in &ds.points {
            extend_bounds(&mut lo, &mut hi, *p);
        }
        let n = ((tets.len().max(1) as f64).cbrt().ceil() as usize).clamp(1, 128);
        let mut inv_cell = [0.0; 3];
        for (k, inv) in inv_cell.iter_mut().enumerate() {
            let mut extent = hi[k] - lo[k];
            if extent.is_nan() || extent <= 0.0 {
                extent = 1.0;
            }
            *inv = n as f64 / extent;
        }
        let mut field = Field {
            points: &ds.points,
            velocity,
            tets,
            lo,
            inv_cell,
            dims: [n; 3],
            start: Vec::new(),
            items: Vec::new(),
        };

        // Two passes over the tetrahedra: count the entries per grid cell, then fill them in.
        let cells = n * n * n;
        let mut start = vec![0usize; cells + 1];
        for tet in &field.tets {
            field.for_cells_of(tet.ids, |c| start[c + 1] += 1);
        }
        let mut acc = 0;
        for s in start.iter_mut() {
            acc += *s;
            *s = acc;
        }
        let mut fill = start.clone();
        let mut items = vec![0u32; start[cells]];
        for (t, tet) in field.tets.iter().enumerate() {
            field.for_cells_of(tet.ids, |c| {
                items[fill[c]] = t as u32;
                fill[c] += 1;
            });
        }
        field.start = start;
        field.items = items;
        field
    }

    /// Calls `f` with the flat index of every grid cell that the bounding box of the tetrahedron `ids` overlaps.
    fn for_cells_of(&self, ids: [u32; 4], mut f: impl FnMut(usize)) {
        let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
        for i in ids {
            extend_bounds(&mut lo, &mut hi, self.points[i as usize]);
        }
        let (a, b) = (self.cell_of(lo), self.cell_of(hi));
        for z in a[2]..=b[2] {
            for y in a[1]..=b[1] {
                for x in a[0]..=b[0] {
                    f(x + self.dims[0] * (y + self.dims[1] * z));
                }
            }
        }
    }

    /// The grid cell containing `p`, clamped to the grid.
    fn cell_of(&self, p: [f64; 3]) -> [usize; 3] {
        let mut c = [0usize; 3];
        for (k, c_k) in c.iter_mut().enumerate() {
            let f = ((p[k] - self.lo[k]) * self.inv_cell[k]).floor();
            *c_k = if f > 0.0 {
                (f as usize).min(self.dims[k] - 1)
            } else {
                0
            };
        }
        c
    }

    /// The state at `p`, or `None` when `p` is outside the mesh. `hint` is the tetrahedron of the last point found,
    /// tried first: most steps stay in the same tetrahedron or a neighbour, which the grid cell then holds.
    fn locate(&self, p: [f64; 3], hint: &mut usize) -> Option<State> {
        if let Some(l) = self.tets.get(*hint).and_then(|t| t.barycentric(p)) {
            return Some(State {
                x: p,
                tet: *hint,
                l,
            });
        }
        let c = self.cell_of(p);
        let flat = c[0] + self.dims[0] * (c[1] + self.dims[1] * c[2]);
        for &t in &self.items[self.start[flat]..self.start[flat + 1]] {
            if let Some(l) = self.tets[t as usize].barycentric(p) {
                *hint = t as usize;
                return Some(State {
                    x: p,
                    tet: t as usize,
                    l,
                });
            }
        }
        None
    }

    /// The velocity at a state: the corner velocities weighted by the barycentric coordinates.
    fn velocity_at(&self, s: &State) -> [f64; 3] {
        let ids = self.tets[s.tet].ids;
        ids.iter().zip(s.l).fold([0.0; 3], |acc, (&i, w)| {
            add(acc, scale(self.velocity[i as usize], w))
        })
    }

    /// The unit direction of the flow at a state, times `sign`, or `None` where the flow is too slow to have one.
    fn direction(&self, s: &State, sign: f64, floor: f64) -> Option<[f64; 3]> {
        let v = self.velocity_at(s);
        let n = norm(v);
        if n.is_nan() || n <= floor {
            return None;
        }
        Some(scale(v, sign / n))
    }

    /// The four `(point id, weight)` pairs of a state.
    fn weights(&self, s: &State) -> Vec<(u32, f64)> {
        let ids = self.tets[s.tet].ids;
        ids.iter().zip(s.l).map(|(&i, w)| (i, w)).collect()
    }

    /// Follows the flow from `start` (`sign` 1) or against it (`sign` -1) by RK4 steps of arc length, up to
    /// `opts.max_steps`. Returns the states, starting with `start`. The trace ends when it leaves the mesh, the flow
    /// becomes too slow or the step stops moving.
    fn trace(&self, start: State, sign: f64, opts: &StreamOptions, floor: f64) -> Vec<State> {
        let mut out = vec![start];
        let mut hint = start.tet;
        let mut cur = start;
        for _ in 0..opts.max_steps {
            let h = opts.step_fraction * self.tets[cur.tet].size;
            let Some(k1) = self.direction(&cur, sign, floor) else {
                break;
            };
            let Some(s2) = self.locate(add(cur.x, scale(k1, 0.5 * h)), &mut hint) else {
                break;
            };
            let Some(k2) = self.direction(&s2, sign, floor) else {
                break;
            };
            let Some(s3) = self.locate(add(cur.x, scale(k2, 0.5 * h)), &mut hint) else {
                break;
            };
            let Some(k3) = self.direction(&s3, sign, floor) else {
                break;
            };
            let Some(s4) = self.locate(add(cur.x, scale(k3, h)), &mut hint) else {
                break;
            };
            let Some(k4) = self.direction(&s4, sign, floor) else {
                break;
            };
            let slope = add(add(k1, scale(k2, 2.0)), add(scale(k3, 2.0), k4));
            let Some(next) = self.locate(add(cur.x, scale(slope, h / 6.0)), &mut hint) else {
                break;
            };
            if norm(sub(next.x, cur.x)) <= 1e-12 * h {
                break;
            }
            out.push(next);
            cur = next;
        }
        out
    }
}

/// Widens the box `lo`..`hi` to contain `p`.
fn extend_bounds(lo: &mut [f64; 3], hi: &mut [f64; 3], p: [f64; 3]) {
    for (k, &v) in p.iter().enumerate() {
        lo[k] = lo[k].min(v);
        hi[k] = hi[k].max(v);
    }
}

fn add(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale(a: [f64; 3], s: f64) -> [f64; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn norm(a: [f64; 3]) -> f64 {
    dot(a, a).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataset::Step;

    /// A box `[0, size[0]] x [0, size[1]] x [0, size[2]]` of `n[0] x n[1] x n[2]` hexahedra.
    fn hex_box(n: [usize; 3], size: [f64; 3]) -> Dataset {
        let id = |i: usize, j: usize, k: usize| (i + (n[0] + 1) * (j + (n[1] + 1) * k)) as u32;
        let mut points = Vec::new();
        for k in 0..=n[2] {
            for j in 0..=n[1] {
                for i in 0..=n[0] {
                    points.push([
                        size[0] * i as f64 / n[0] as f64,
                        size[1] * j as f64 / n[1] as f64,
                        size[2] * k as f64 / n[2] as f64,
                    ]);
                }
            }
        }
        let mut cell_types = Vec::new();
        let mut cell_offsets = vec![0];
        let mut connectivity = Vec::new();
        for k in 0..n[2] {
            for j in 0..n[1] {
                for i in 0..n[0] {
                    connectivity.extend([
                        id(i, j, k),
                        id(i + 1, j, k),
                        id(i + 1, j + 1, k),
                        id(i, j + 1, k),
                        id(i, j, k + 1),
                        id(i + 1, j, k + 1),
                        id(i + 1, j + 1, k + 1),
                        id(i, j + 1, k + 1),
                    ]);
                    cell_types.push(cell::HEXAHEDRON);
                    cell_offsets.push(connectivity.len());
                }
            }
        }
        Dataset {
            points,
            cell_types,
            cell_offsets,
            connectivity,
            polyhedra: Default::default(),
            steps: vec![Step {
                time: 0.0,
                point_data: vec![],
                cell_data: vec![],
            }],
        }
    }

    /// The same mesh as `hex`, each hexahedron split into six tetrahedra written out here.
    fn hexes_to_tets(hex: &Dataset) -> Dataset {
        let mut out = Dataset {
            points: hex.points.clone(),
            steps: hex.steps.clone(),
            cell_offsets: vec![0],
            ..Dataset::default()
        };
        for i in 0..hex.cell_count() {
            let c = hex.cell(i);
            let tets = [
                [c[0], c[1], c[2], c[6]],
                [c[0], c[2], c[3], c[6]],
                [c[0], c[3], c[7], c[6]],
                [c[0], c[7], c[4], c[6]],
                [c[0], c[4], c[5], c[6]],
                [c[0], c[5], c[1], c[6]],
            ];
            for t in tets {
                out.connectivity.extend(t);
                out.cell_types.push(cell::TETRA);
                out.cell_offsets.push(out.connectivity.len());
            }
        }
        out
    }

    /// One cell of `kind` over `points`, using them in order.
    fn single_cell(points: Vec<[f64; 3]>, kind: u8) -> Dataset {
        let n = cell::corners(kind).unwrap();
        Dataset {
            connectivity: (0..n as u32).collect(),
            cell_types: vec![kind],
            cell_offsets: vec![0, n],
            points,
            steps: hex_box([1, 1, 1], [1.0; 3]).steps,
            ..Dataset::default()
        }
    }

    fn tet_volume(p: [[f64; 3]; 4]) -> f64 {
        dot(sub(p[1], p[0]), cross(sub(p[2], p[0]), sub(p[3], p[0]))).abs() / 6.0
    }

    /// The summed absolute volume of the tetrahedra a dataset splits into.
    fn split_volume(ds: &Dataset) -> (f64, usize) {
        let (tets, skipped) = tetrahedra(ds);
        let vol = tets
            .iter()
            .map(|t| tet_volume(t.map(|i| ds.points[i as usize])))
            .sum();
        (vol, skipped)
    }

    fn area(s: &Section) -> f64 {
        s.triangles
            .iter()
            .map(|t| {
                let p = t.map(|i| s.positions[i as usize]);
                0.5 * norm(cross(sub(p[1], p[0]), sub(p[2], p[0])))
            })
            .sum()
    }

    #[test]
    fn cell_splits_fill_their_cells() {
        let (vol, skipped) = split_volume(&hex_box([1, 1, 1], [1.0; 3]));
        assert!((vol - 1.0).abs() < 1e-12, "hexahedron: {vol}");
        assert_eq!(skipped, 0);

        let voxel = single_cell(
            vec![
                [0., 0., 0.],
                [1., 0., 0.],
                [0., 1., 0.],
                [1., 1., 0.],
                [0., 0., 1.],
                [1., 0., 1.],
                [0., 1., 1.],
                [1., 1., 1.],
            ],
            cell::VOXEL,
        );
        let (vol, _) = split_volume(&voxel);
        assert!((vol - 1.0).abs() < 1e-12, "voxel: {vol}");

        let wedge = single_cell(
            vec![
                [0., 0., 0.],
                [1., 0., 0.],
                [0., 1., 0.],
                [0., 0., 1.],
                [1., 0., 1.],
                [0., 1., 1.],
            ],
            cell::WEDGE,
        );
        let (vol, _) = split_volume(&wedge);
        assert!((vol - 0.5).abs() < 1e-12, "wedge: {vol}");

        // Apex above the middle of the base: volume 1/3.
        let pyramid = single_cell(
            vec![
                [0., 0., 0.],
                [1., 0., 0.],
                [1., 1., 0.],
                [0., 1., 0.],
                [0.5, 0.5, 1.],
            ],
            cell::PYRAMID,
        );
        let (vol, _) = split_volume(&pyramid);
        assert!((vol - 1.0 / 3.0).abs() < 1e-12, "pyramid: {vol}");
    }

    #[test]
    fn plane_through_the_box_gives_its_cross_section() {
        let hex = hex_box([2, 1, 1], [2.0, 1.0, 1.0]);
        let tets = hexes_to_tets(&hex);
        for ds in [&hex, &tets] {
            for normal in [[0.0, 0.0, 1.0], [0.0, 0.0, 3.0]] {
                let s = plane_section(
                    ds,
                    Plane {
                        origin: [0.0, 0.0, 0.5],
                        normal,
                    },
                );
                assert_eq!(s.skipped_cells, 0);
                assert!((area(&s) - 2.0).abs() < 1e-9, "area {}", area(&s));
                assert_eq!(s.positions.len(), s.interp.len());
                for (p, &(a, b, t)) in s.positions.iter().zip(&s.interp) {
                    assert!((p[2] - 0.5).abs() < 1e-12);
                    let (pa, pb) = (ds.points[a as usize], ds.points[b as usize]);
                    let rebuilt = add(scale(pa, 1.0 - t), scale(pb, t));
                    assert!(norm(sub(rebuilt, *p)) < 1e-12);
                }
                for t in &s.triangles {
                    let p = t.map(|i| s.positions[i as usize]);
                    assert!(cross(sub(p[1], p[0]), sub(p[2], p[0]))[2] > 0.0);
                }
            }
        }
    }

    #[test]
    fn plane_that_misses_the_mesh_gives_nothing() {
        let ds = hex_box([2, 1, 1], [2.0, 1.0, 1.0]);
        let s = plane_section(
            &ds,
            Plane {
                origin: [0.0, 0.0, 5.0],
                normal: [0.0, 0.0, 1.0],
            },
        );
        assert!(s.positions.is_empty() && s.triangles.is_empty());
        let s = plane_section(
            &ds,
            Plane {
                origin: [0.0, 0.0, 0.5],
                normal: [0.0; 3],
            },
        );
        assert!(s.positions.is_empty() && s.triangles.is_empty());
    }

    #[test]
    fn plane_through_mesh_points_gives_clean_triangles() {
        let hex = hex_box([2, 1, 1], [2.0, 1.0, 1.0]);
        let tets = hexes_to_tets(&hex);
        for ds in [&hex, &tets] {
            // x = 1 passes through the middle nodes.
            let s = plane_section(
                ds,
                Plane {
                    origin: [1.0, 0.0, 0.0],
                    normal: [1.0, 0.0, 0.0],
                },
            );
            assert!((area(&s) - 1.0).abs() < 1e-9, "area {}", area(&s));
            assert!(s.positions.iter().flatten().all(|v| v.is_finite()));
            for t in &s.triangles {
                let p = t.map(|i| s.positions[i as usize]);
                assert!(norm(cross(sub(p[1], p[0]), sub(p[2], p[0]))) > 1e-9);
            }
            // The bottom face lies on the plane, so every corner counts as above and nothing is cut.
            let s = plane_section(
                ds,
                Plane {
                    origin: [0.0, 0.0, 0.0],
                    normal: [0.0, 0.0, 1.0],
                },
            );
            assert!(s.triangles.is_empty());
            // The top face lies on the plane: the cut is that face, with no NaN.
            let s = plane_section(
                ds,
                Plane {
                    origin: [0.0, 0.0, 1.0],
                    normal: [0.0, 0.0, 1.0],
                },
            );
            assert!(s.positions.iter().flatten().all(|v| v.is_finite()));
            assert!((area(&s) - 2.0).abs() < 1e-9, "area {}", area(&s));
            for t in &s.triangles {
                let p = t.map(|i| s.positions[i as usize]);
                assert!(cross(sub(p[1], p[0]), sub(p[2], p[0]))[2] > 0.0);
            }
        }
    }

    #[test]
    fn polyhedra_are_counted_as_skipped() {
        let mut ds = hex_box([1, 1, 1], [1.0; 3]);
        let base = ds.points.len() as u32;
        let shift = [2.0, 0.0, 0.0];
        for p in [
            [0., 0., 0.],
            [1., 0., 0.],
            [1., 1., 0.],
            [0., 1., 0.],
            [0., 0., 1.],
            [1., 0., 1.],
            [1., 1., 1.],
            [0., 1., 1.],
        ] {
            ds.points.push(add(p, shift));
        }
        ds.cell_types.push(cell::POLYHEDRON);
        ds.connectivity.extend(base..base + 8);
        ds.cell_offsets.push(ds.connectivity.len());
        let faces = [
            [0, 3, 2, 1],
            [4, 5, 6, 7],
            [0, 1, 5, 4],
            [1, 2, 6, 5],
            [2, 3, 7, 6],
            [3, 0, 4, 7],
        ];
        let faces = faces
            .iter()
            .map(|f| f.iter().map(|&i| base + i).collect())
            .collect();
        ds.polyhedra.insert(1, faces);
        ds.validate().unwrap();

        let s = plane_section(
            &ds,
            Plane {
                origin: [0.0, 0.0, 0.5],
                normal: [0.0, 0.0, 1.0],
            },
        );
        assert_eq!(s.skipped_cells, 1);
        assert!((area(&s) - 1.0).abs() < 1e-9, "only the hexahedron is cut");
    }

    #[test]
    fn seeds_on_a_line_are_evenly_spaced() {
        let a = [0.0, 0.0, 0.0];
        let b = [1.0, 2.0, 0.0];
        let s = seeds_on_line(a, b, 3);
        assert_eq!(s, vec![a, [0.5, 1.0, 0.0], b]);
        assert_eq!(seeds_on_line(a, b, 1), vec![[0.5, 1.0, 0.0]]);
        assert!(seeds_on_line(a, b, 0).is_empty());
    }

    /// Each point of a line must be the weighted sum of its corner points.
    fn check_weights(ds: &Dataset, line: &Streamline) {
        assert_eq!(line.points.len(), line.weights.len());
        for (p, w) in line.points.iter().zip(&line.weights) {
            let total: f64 = w.iter().map(|(_, wt)| wt).sum();
            assert!((total - 1.0).abs() < 1e-9, "weights sum to {total}");
            let mut q = [0.0; 3];
            for &(i, wt) in w {
                q = add(q, scale(ds.points[i as usize], wt));
            }
            assert!(norm(sub(q, *p)) < 1e-9, "weights do not give the point");
        }
    }

    #[test]
    fn uniform_flow_gives_straight_lines_across_the_box() {
        let ds = hex_box([2, 1, 1], [2.0, 1.0, 1.0]);
        let vel = vec![[1.0, 0.0, 0.0]; ds.points.len()];
        let opts = StreamOptions {
            seeds: seeds_on_line([0.1, 0.1, 0.1], [0.1, 0.9, 0.9], 5),
            max_steps: 1000,
            step_fraction: 0.2,
            both_directions: false,
        };
        let lines = streamlines(&ds, &vel, &opts);
        assert_eq!(lines.len(), 5);
        for (line, seed) in lines.iter().zip(&opts.seeds) {
            let last = line.points.last().unwrap();
            assert!(last[0] > 1.79 && last[0] <= 2.0 + 1e-9, "ends at {last:?}");
            for p in &line.points {
                assert!((p[1] - seed[1]).abs() < 1e-9);
                assert!((p[2] - seed[2]).abs() < 1e-9);
            }
            assert!(line.points.windows(2).all(|w| w[1][0] > w[0][0]));
            check_weights(&ds, line);
        }
    }

    #[test]
    fn both_directions_join_at_the_seed_once() {
        let ds = hex_box([2, 1, 1], [2.0, 1.0, 1.0]);
        let vel = vec![[1.0, 0.0, 0.0]; ds.points.len()];
        let opts = StreamOptions {
            seeds: vec![[1.0, 0.5, 0.5]],
            max_steps: 1000,
            step_fraction: 0.2,
            both_directions: true,
        };
        let lines = streamlines(&ds, &vel, &opts);
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert!(line.points.windows(2).all(|w| w[1][0] > w[0][0]));
        assert_eq!(line.points.iter().filter(|p| p[0] == 1.0).count(), 1);
        assert!(line.points.first().unwrap()[0] < 0.2);
        assert!(line.points.last().unwrap()[0] > 1.8);
        check_weights(&ds, line);
    }

    #[test]
    fn rotating_flow_keeps_its_distance_to_the_axis() {
        let ds = hex_box([2, 1, 1], [2.0, 1.0, 1.0]);
        // A rigid rotation about the axis through (1, 0.5), linear so the interpolation is exact.
        let vel: Vec<[f64; 3]> = ds
            .points
            .iter()
            .map(|p| [-(p[1] - 0.5), p[0] - 1.0, 0.0])
            .collect();
        let opts = StreamOptions {
            seeds: vec![[1.3, 0.5, 0.5]],
            max_steps: 200,
            step_fraction: 0.01,
            both_directions: false,
        };
        let lines = streamlines(&ds, &vel, &opts);
        assert_eq!(lines.len(), 1);
        // 200 steps of 0.01 is a little over one turn of the radius 0.3 circle (length 1.885).
        let line = &lines[0];
        assert_eq!(line.points.len(), 201);
        for p in &line.points {
            let r = ((p[0] - 1.0).powi(2) + (p[1] - 0.5).powi(2)).sqrt();
            assert!((r - 0.3).abs() < 1e-3, "radius {r} at {p:?}");
        }
        check_weights(&ds, line);
    }

    #[test]
    fn seeds_outside_and_zero_flow_give_no_lines() {
        let ds = hex_box([2, 1, 1], [2.0, 1.0, 1.0]);
        let vel = vec![[1.0, 0.0, 0.0]; ds.points.len()];
        let outside = StreamOptions {
            seeds: vec![[-1.0, 0.5, 0.5], [5.0, 5.0, 5.0]],
            max_steps: 100,
            step_fraction: 0.1,
            both_directions: true,
        };
        assert!(streamlines(&ds, &vel, &outside).is_empty());

        let still = vec![[0.0; 3]; ds.points.len()];
        let inside = StreamOptions {
            seeds: vec![[1.0, 0.5, 0.5]],
            ..outside
        };
        assert!(streamlines(&ds, &still, &inside).is_empty());
        assert!(streamlines(&ds, &vel[1..], &inside).is_empty());
    }

    /// Timing for a mesh of about a million tetrahedra with 50 streamlines of 2000 steps. Run with
    /// `cargo test --release -p physical-sim-results -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn large_mesh_is_fast_enough() {
        let ds = hex_box([60, 60, 60], [60.0; 3]);
        let vel = vec![[1.0, 0.2, 0.0]; ds.points.len()];
        let opts = StreamOptions {
            seeds: seeds_on_line([0.5, 0.5, 0.5], [0.5, 59.5, 59.5], 50),
            max_steps: 2000,
            step_fraction: 0.02,
            both_directions: true,
        };
        let t = std::time::Instant::now();
        let s = plane_section(
            &ds,
            Plane {
                origin: [0.0, 0.0, 30.0],
                normal: [0.0, 0.0, 1.0],
            },
        );
        println!(
            "plane section: {:?}, {} triangles",
            t.elapsed(),
            s.triangles.len()
        );
        let t = std::time::Instant::now();
        let lines = streamlines(&ds, &vel, &opts);
        println!("streamlines: {:?}, {} lines", t.elapsed(), lines.len());
        assert_eq!(lines.len(), 50);
    }
}
