//! [`SimResult`]: the one result format the simulation card draws, and [`pages`], which cuts it into the pages the
//! card fetches one by one (like the G-code view), so a large result stays usable.
//!
//! The coordinates are the engine's, Z up, in the model's units. Values are plain numbers in the unit the field
//! names; the card picks the colours.
//!
//! # Pages
//!
//! Page 0 is the header: everything except the bulk arrays. Every page has `kind: "simulation"` and `next_page`
//! (null on the last). The later pages carry `chunks`, each one a slice of one bulk array:
//!
//! | `what` | keys | `data` |
//! |---|---|---|
//! | `positions` | `object`, `start` | x, y, z per vertex, from vertex `start / 3` |
//! | `triangles` | `object`, `start` | vertex indices, three per triangle |
//! | `strips` | `object` | for line objects: the first vertex of each polyline, then the vertex count |
//! | `values` | `object`, `field`, `step`, `start` | one value per vertex |
//! | `displacement` | `object`, `step`, `start` | x, y, z per vertex |
//! | `poses` | `body`, `start` | x, y, z, qw, qx, qy, qz per step, from step `start / 7` |
//! | `particles` | `set`, `step`, `start` | x, y, z per particle |
//!
//! `start` is the index in the full array where `data` begins. Geometry comes first, then displacements, then values
//! and poses, so the card can draw the shape before the values arrive.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub const FORMAT: &str = "physical-sim-result";
pub const VERSION: u32 = 1;

/// Numbers per page, roughly. Keeps each page under a few megabytes of JSON.
pub const PAGE_NUMBERS: usize = 150_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimResult {
    pub format: String,
    pub version: u32,
    /// The time of each step. At least one.
    pub times: Vec<f64>,
    pub time_unit: String,
    pub bbox: BBox,
    /// Surfaces and line sets: the part, its sections, streamlines, the context models and meshes of bodies.
    pub objects: Vec<Object>,
    /// The fields drawn on objects, in the order the card offers them; the first is shown first.
    pub fields: Vec<FieldInfo>,
    /// Rigid bodies moving over time (multibody results).
    pub bodies: Vec<Body>,
    /// Particles over time (soft bodies, granular and fluid particles).
    pub particles: Vec<ParticleSet>,
    /// Values over time or over a parameter, for the plot view.
    pub series: Vec<Series>,
    /// What the conversion did that the person should know, such as averaging cell values to points or keeping
    /// every second step.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BBox {
    pub min: [f64; 3],
    pub max: [f64; 3],
}

impl BBox {
    pub const EMPTY: BBox = BBox {
        min: [f64::INFINITY; 3],
        max: [f64::NEG_INFINITY; 3],
    };

    pub fn add(&mut self, p: [f64; 3]) {
        for ((lo, hi), v) in self.min.iter_mut().zip(&mut self.max).zip(p) {
            if v.is_finite() {
                *lo = lo.min(v);
                *hi = hi.max(v);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        (0..3).any(|i| self.min[i] > self.max[i])
    }

    /// The bounding box, or a unit box at the origin when nothing was added (so the card always has a frame).
    pub fn or_unit(self) -> BBox {
        if self.is_empty() {
            BBox {
                min: [0.0; 3],
                max: [1.0; 3],
            }
        } else {
            self
        }
    }

    pub fn diagonal(&self) -> f64 {
        (0..3)
            .map(|i| (self.max[i] - self.min[i]).powi(2))
            .sum::<f64>()
            .sqrt()
    }
}

/// What an object is, which decides how the card draws it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The simulated part's outer surface, coloured by the field.
    Part,
    /// A cut through the volume, coloured by the field.
    Section,
    /// Polylines through a flow, coloured by the field.
    Streamlines,
    /// Lines the engine wrote itself (beams, edges, precomputed streamlines).
    Lines,
    /// What the part fits around, drawn faintly (the phone in its case).
    Context,
    /// The mesh of a rigid body; the body's poses move it.
    Body,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Object {
    pub name: String,
    pub role: Role,
    /// x, y, z per vertex.
    pub positions: Vec<f32>,
    /// Three vertex indices per triangle. Empty for line objects.
    pub triangles: Vec<u32>,
    /// For line objects: where each polyline starts, then the vertex count (so polyline `i` is
    /// `strips[i]..strips[i + 1]`). Empty for surfaces.
    pub strips: Vec<u32>,
    /// Field name to values: per step, one value per vertex. A field an object lacks is drawn without colour.
    pub values: BTreeMap<String, Vec<Vec<f32>>>,
    /// Per step, x, y, z per vertex: the displacement to deform the shape by (unscaled). Empty for none.
    pub displacement: Vec<Vec<f32>>,
}

impl Object {
    pub fn vertex_count(&self) -> usize {
        self.positions.len() / 3
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldInfo {
    /// The key in [`Object::values`].
    pub name: String,
    /// What the card shows, such as "Stress (von Mises)".
    pub label: String,
    /// Such as "MPa". Empty when unknown.
    pub unit: String,
    /// Over every object and step. `[0, 0]` when the field has no finite value.
    pub range: [f64; 2],
    /// Per step.
    pub step_ranges: Vec<[f64; 2]>,
}

/// A rigid body: a shape and its pose at every step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Body {
    pub name: String,
    pub shape: Shape,
    /// x, y, z, qw, qx, qy, qz per step (position, then a unit quaternion). Length: 7 × steps.
    pub poses: Vec<f32>,
}

/// The shape of a body, centred on its pose. Sizes are full lengths, not half lengths.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Shape {
    Box {
        size: [f64; 3],
    },
    Sphere {
        radius: f64,
    },
    /// Along the body's z axis. `length` is the cylinder part, without the caps.
    Capsule {
        radius: f64,
        length: f64,
    },
    /// Along the body's z axis.
    Cylinder {
        radius: f64,
        length: f64,
    },
    /// The object (with role `body`) at this index of [`SimResult::objects`], in the body's frame.
    Mesh {
        object: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParticleSet {
    pub name: String,
    pub radius: f64,
    /// Per step, x, y, z per particle. Every step has the same particle count.
    pub positions: Vec<Vec<f32>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Series {
    pub name: String,
    pub x_label: String,
    #[serde(default)]
    pub x_unit: String,
    pub y_label: String,
    #[serde(default)]
    pub y_unit: String,
    pub x: Vec<f64>,
    pub y: Vec<f64>,
}

impl SimResult {
    /// An empty result with one step at time 0, to fill in.
    pub fn new() -> Self {
        SimResult {
            format: FORMAT.into(),
            version: VERSION,
            times: vec![0.0],
            time_unit: "s".into(),
            bbox: BBox::EMPTY,
            objects: vec![],
            fields: vec![],
            bodies: vec![],
            particles: vec![],
            series: vec![],
            notes: vec![],
        }
    }

    /// Sets `bbox` from the objects (in their rest shape), the particles and the body positions.
    pub fn compute_bbox(&mut self) {
        let mut b = BBox::EMPTY;
        for o in self.objects.iter().filter(|o| o.role != Role::Body) {
            for p in o.positions.as_chunks::<3>().0 {
                b.add([p[0] as f64, p[1] as f64, p[2] as f64]);
            }
        }
        for s in &self.particles {
            for step in &s.positions {
                for p in step.as_chunks::<3>().0 {
                    b.add([p[0] as f64, p[1] as f64, p[2] as f64]);
                }
            }
        }
        for body in &self.bodies {
            let reach = match &body.shape {
                Shape::Box { size } => size.iter().map(|s| s * s).sum::<f64>().sqrt() / 2.0,
                Shape::Sphere { radius } => *radius,
                Shape::Capsule { radius, length } => radius + length / 2.0,
                Shape::Cylinder { radius, length } => {
                    (radius * radius + length * length / 4.0).sqrt()
                }
                Shape::Mesh { object } => self
                    .objects
                    .get(*object)
                    .map(|o| {
                        o.positions
                            .as_chunks::<3>()
                            .0
                            .iter()
                            .map(|p| ((p[0] * p[0] + p[1] * p[1] + p[2] * p[2]) as f64).sqrt())
                            .fold(0.0, f64::max)
                    })
                    .unwrap_or(0.0),
            };
            for p in body.poses.as_chunks::<7>().0 {
                for d in [-reach, reach] {
                    b.add([p[0] as f64 + d, p[1] as f64 + d, p[2] as f64 + d]);
                }
            }
        }
        self.bbox = b.or_unit();
    }

    /// Sets each field's `range` and `step_ranges` from the values on every object.
    pub fn compute_ranges(&mut self) {
        for f in &mut self.fields {
            let mut steps = vec![[f64::INFINITY, f64::NEG_INFINITY]; self.times.len()];
            for o in &self.objects {
                if let Some(per_step) = o.values.get(&f.name) {
                    for (s, vals) in per_step.iter().enumerate().take(steps.len()) {
                        for &v in vals.iter().filter(|v| v.is_finite()) {
                            steps[s][0] = steps[s][0].min(v as f64);
                            steps[s][1] = steps[s][1].max(v as f64);
                        }
                    }
                }
            }
            let fix = |r: [f64; 2]| if r[0] <= r[1] { r } else { [0.0, 0.0] };
            let all = steps
                .iter()
                .fold([f64::INFINITY, f64::NEG_INFINITY], |a, r| {
                    [a[0].min(r[0]), a[1].max(r[1])]
                });
            f.range = fix(all);
            f.step_ranges = steps.into_iter().map(fix).collect();
        }
    }
}

impl Default for SimResult {
    fn default() -> Self {
        Self::new()
    }
}

/// One slice of a bulk array, before it is placed on a page.
struct Chunk {
    head: Value,
    data: Vec<Value>,
}

/// Cuts `r` into pages: the header first, then the bulk arrays in chunks (see the module docs).
pub fn pages(r: &SimResult) -> Vec<Value> {
    let mut chunks: Vec<Chunk> = Vec::new();
    let num = |v: f32| json!(v);
    let mut push = |head: Value, data: Vec<Value>| {
        // Long arrays are split so no chunk is bigger than a page.
        let total = data.len();
        let mut start = 0;
        let mut data = data;
        while start < total || (total == 0 && start == 0) {
            let take = (total - start).min(PAGE_NUMBERS);
            let rest = data.split_off(take);
            let mut h = head.clone();
            if h.get("start").is_some() {
                h["start"] = json!(h["start"].as_u64().unwrap_or(0) as usize + start);
            }
            chunks.push(Chunk { head: h, data });
            data = rest;
            start += take;
            if total == 0 {
                break;
            }
        }
    };
    for (i, o) in r.objects.iter().enumerate() {
        push(
            json!({"what": "positions", "object": i, "start": 0}),
            o.positions.iter().map(|&v| num(v)).collect(),
        );
        if !o.triangles.is_empty() {
            push(
                json!({"what": "triangles", "object": i, "start": 0}),
                o.triangles.iter().map(|&v| json!(v)).collect(),
            );
        }
        if !o.strips.is_empty() {
            push(
                json!({"what": "strips", "object": i, "start": 0}),
                o.strips.iter().map(|&v| json!(v)).collect(),
            );
        }
    }
    for (i, o) in r.objects.iter().enumerate() {
        for (s, d) in o.displacement.iter().enumerate() {
            push(
                json!({"what": "displacement", "object": i, "step": s, "start": 0}),
                d.iter().map(|&v| num(v)).collect(),
            );
        }
    }
    for f in &r.fields {
        for (i, o) in r.objects.iter().enumerate() {
            if let Some(per_step) = o.values.get(&f.name) {
                for (s, vals) in per_step.iter().enumerate() {
                    push(
                        json!({"what": "values", "object": i, "field": f.name, "step": s, "start": 0}),
                        vals.iter().map(|&v| num(v)).collect(),
                    );
                }
            }
        }
    }
    for (i, b) in r.bodies.iter().enumerate() {
        push(
            json!({"what": "poses", "body": i, "start": 0}),
            b.poses.iter().map(|&v| num(v)).collect(),
        );
    }
    for (i, p) in r.particles.iter().enumerate() {
        for (s, pos) in p.positions.iter().enumerate() {
            push(
                json!({"what": "particles", "set": i, "step": s, "start": 0}),
                pos.iter().map(|&v| num(v)).collect(),
            );
        }
    }

    // Pack chunks onto pages up to the budget.
    let mut packed: Vec<Vec<Value>> = Vec::new();
    let mut used = usize::MAX;
    for c in chunks {
        let n = c.data.len().max(1);
        if used.saturating_add(n) > PAGE_NUMBERS {
            packed.push(Vec::new());
            used = 0;
        }
        used += n;
        let mut v = c.head;
        v["data"] = Value::Array(c.data);
        packed.last_mut().expect("a page was opened").push(v);
    }

    let total = packed.len() + 1;
    let next = |i: usize| {
        if i + 1 < total {
            json!(i + 1)
        } else {
            Value::Null
        }
    };
    let objects: Vec<Value> = r
        .objects
        .iter()
        .map(|o| {
            json!({
                "name": o.name,
                "role": o.role,
                "vertex_count": o.vertex_count(),
                "triangle_count": o.triangles.len() / 3,
                "strip_count": o.strips.len().saturating_sub(1),
                "fields": o.values.keys().collect::<Vec<_>>(),
                "has_displacement": !o.displacement.is_empty(),
            })
        })
        .collect();
    let bodies: Vec<Value> = r
        .bodies
        .iter()
        .map(|b| json!({"name": b.name, "shape": b.shape}))
        .collect();
    let particles: Vec<Value> = r
        .particles
        .iter()
        .map(|p| {
            json!({
                "name": p.name,
                "radius": p.radius,
                "count": p.positions.first().map_or(0, |s| s.len() / 3),
            })
        })
        .collect();
    let mut out = vec![json!({
        "kind": "simulation",
        "format": r.format,
        "version": r.version,
        "page_count": total,
        "times": r.times,
        "time_unit": r.time_unit,
        "bbox": r.bbox,
        "objects": objects,
        "fields": r.fields,
        "bodies": bodies,
        "particles": particles,
        "series": r.series,
        "notes": r.notes,
        "next_page": next(0),
    })];
    for (i, chunks) in packed.into_iter().enumerate() {
        out.push(json!({"kind": "simulation", "chunks": chunks, "next_page": next(i + 1)}));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn triangle(values: Vec<Vec<f32>>) -> Object {
        Object {
            name: "part".into(),
            role: Role::Part,
            positions: vec![0., 0., 0., 1., 0., 0., 0., 1., 0.],
            triangles: vec![0, 1, 2],
            strips: vec![],
            values: BTreeMap::from([("T".to_string(), values)]),
            displacement: vec![],
        }
    }

    #[test]
    fn ranges_cover_every_step_and_ignore_nan() {
        let mut r = SimResult::new();
        r.times = vec![0.0, 1.0];
        r.objects
            .push(triangle(vec![vec![1., 2., f32::NAN], vec![-1., 5., 0.]]));
        r.fields.push(FieldInfo {
            name: "T".into(),
            label: "Temperature".into(),
            unit: "K".into(),
            range: [0.0; 2],
            step_ranges: vec![],
        });
        r.compute_ranges();
        assert_eq!(r.fields[0].range, [-1.0, 5.0]);
        assert_eq!(r.fields[0].step_ranges, vec![[1.0, 2.0], [-1.0, 5.0]]);
        r.compute_bbox();
        assert_eq!(r.bbox.max, [1.0, 1.0, 0.0]);
    }

    #[test]
    fn pages_put_the_header_first_and_split_long_arrays() {
        let mut r = SimResult::new();
        let n = PAGE_NUMBERS; // more numbers than a page: positions alone need two pages
        let mut o = triangle(vec![vec![0.0; n]]);
        o.positions = vec![0.5; n * 3];
        r.objects.push(o);
        r.fields.push(FieldInfo {
            name: "T".into(),
            label: "T".into(),
            unit: String::new(),
            range: [0.0; 2],
            step_ranges: vec![],
        });
        let pages = pages(&r);
        assert_eq!(pages[0]["kind"], "simulation");
        assert_eq!(pages[0]["page_count"], pages.len());
        assert_eq!(pages[0]["objects"][0]["vertex_count"], n);
        assert!(pages[0].get("chunks").is_none());
        let mut positions = 0;
        let mut starts = vec![];
        for (i, p) in pages.iter().enumerate() {
            let want = if i + 1 < pages.len() {
                json!(i + 1)
            } else {
                Value::Null
            };
            assert_eq!(p["next_page"], want);
            for c in p["chunks"].as_array().into_iter().flatten() {
                assert!(c["data"].as_array().unwrap().len() <= PAGE_NUMBERS);
                if c["what"] == "positions" {
                    starts.push(c["start"].as_u64().unwrap());
                    positions += c["data"].as_array().unwrap().len();
                }
            }
        }
        assert_eq!(positions, n * 3);
        assert_eq!(
            starts,
            vec![0, PAGE_NUMBERS as u64, 2 * PAGE_NUMBERS as u64]
        );
    }
}
