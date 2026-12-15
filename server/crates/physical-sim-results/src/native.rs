//! Inputs that are not meshes from a solver: the result format written directly as JSON (motion, particles and
//! plots, from a script that drives MuJoCo, PyBullet, Genesis and the like), CSV tables for plots, and STL files for
//! context models and the shapes of bodies.

use crate::ResultError;
use crate::result::{Body, Object, ParticleSet, Role, Series, Shape, SimResult};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Component, Path};

/// How to write the JSON result format and plot CSVs, for agents (`simulator_info` gives it).
pub const GUIDE: &str = "Write a .json file: {\"format\": \"physical-sim-result\", \"version\": 1, \"times\": \
[t0, t1, ...], \"time_unit\": \"s\", \"bodies\": [{\"name\": \"lid\", \"shape\": SHAPE, \"poses\": [[x, y, z, qw, \
qx, qy, qz] per time]}], \"particles\": [{\"name\": \"foam\", \"radius\": r, \"positions\": [[x, y, z, x, y, z, \
...] per time]}], \"series\": [{\"name\": \"force\", \"x_label\": \"displacement\", \"x_unit\": \"mm\", \
\"y_label\": \"force\", \"y_unit\": \"N\", \"x\": [...], \"y\": [...]}]}. SHAPE is {\"type\": \"box\", \
\"size\": [x, y, z]}, {\"type\": \"sphere\", \"radius\": r}, {\"type\": \"capsule\" or \"cylinder\", \"radius\": \
r, \"length\": l} along the body's z, or {\"type\": \"mesh\", \"path\": \"part.stl\"} next to the JSON in the \
body's frame. Z up, the model's units, full sizes (not half). bodies, particles and series are each optional. \
For a plot alone a .csv works too: the first column is x, every other column a series, units in brackets in \
the header (`displacement [mm],force [N]`).";

/// Most bodies in one result.
pub const MAX_BODIES: usize = 256;
/// Most particles in one set, per step.
pub const MAX_PARTICLES: usize = 500_000;
/// Most series in one plot.
pub const MAX_SERIES: usize = 16;
/// Most points in one series.
pub const MAX_SERIES_POINTS: usize = 200_000;
/// Most triangles in one STL file.
pub const MAX_STL_TRIANGLES: usize = 2_000_000;

/// The JSON a script writes: the result format with bodies, particles and series, and mesh shapes given as STL
/// files next to the JSON.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    format: String,
    version: u32,
    #[serde(default)]
    times: Vec<f64>,
    #[serde(default)]
    time_unit: Option<String>,
    #[serde(default)]
    bodies: Vec<BodyInput>,
    #[serde(default)]
    particles: Vec<ParticlesInput>,
    #[serde(default)]
    series: Vec<Series>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BodyInput {
    name: String,
    shape: ShapeInput,
    /// One `[x, y, z, qw, qx, qy, qz]` per step.
    poses: Vec<[f64; 7]>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ShapeInput {
    Box {
        size: [f64; 3],
    },
    Sphere {
        radius: f64,
    },
    Capsule {
        radius: f64,
        length: f64,
    },
    Cylinder {
        radius: f64,
        length: f64,
    },
    /// An STL file, relative to the JSON's folder, in the body's own frame.
    Mesh {
        path: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ParticlesInput {
    name: String,
    radius: f64,
    /// Per step, x, y, z per particle.
    positions: Vec<Vec<f64>>,
}

/// Reads a result JSON (see the module docs). `path`'s folder is where its mesh shapes are looked up.
pub fn read_json(path: &Path) -> Result<SimResult, ResultError> {
    let text = std::fs::read(path).map_err(|e| ResultError::io(path, e))?;
    let input: Input =
        serde_json::from_slice(&text).map_err(|e| ResultError::format(path, e.to_string()))?;
    let bad = |m: String| Err(ResultError::format(path, m));
    if input.format != crate::result::FORMAT || input.version != crate::result::VERSION {
        return bad(format!(
            "`format` must be \"{}\" and `version` {}",
            crate::result::FORMAT,
            crate::result::VERSION
        ));
    }
    let mut r = SimResult::new();
    let steps = if input.times.is_empty() {
        1
    } else {
        input.times.len()
    };
    if !input.times.is_empty() {
        if input.times.iter().any(|t| !t.is_finite()) {
            return bad("`times` has a value that is not a number".into());
        }
        r.times = input.times;
    }
    if let Some(u) = input.time_unit {
        r.time_unit = u;
    }
    if input.bodies.len() > MAX_BODIES {
        return bad(format!(
            "{} bodies; at most {MAX_BODIES}",
            input.bodies.len()
        ));
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    for b in input.bodies {
        if b.poses.len() != steps {
            return bad(format!(
                "body `{}` has {} poses for {steps} times; give one pose per time",
                b.name,
                b.poses.len()
            ));
        }
        let shape = match b.shape {
            ShapeInput::Box { size } if size.iter().all(|s| *s > 0.0) => Shape::Box { size },
            ShapeInput::Sphere { radius } if radius > 0.0 => Shape::Sphere { radius },
            ShapeInput::Capsule { radius, length } if radius > 0.0 && length >= 0.0 => {
                Shape::Capsule { radius, length }
            }
            ShapeInput::Cylinder { radius, length } if radius > 0.0 && length > 0.0 => {
                Shape::Cylinder { radius, length }
            }
            ShapeInput::Mesh { path: rel } => {
                let stl = inside(dir, &rel).ok_or_else(|| {
                    ResultError::format(
                        path,
                        format!("the mesh `{rel}` of body `{}` must be a relative path inside the JSON's folder", b.name),
                    )
                })?;
                let mut o = read_stl(&stl)?;
                o.name = b.name.clone();
                o.role = Role::Body;
                r.objects.push(o);
                Shape::Mesh {
                    object: r.objects.len() - 1,
                }
            }
            _ => {
                return bad(format!(
                    "body `{}` has a shape with a size that is not positive",
                    b.name
                ));
            }
        };
        let mut poses = Vec::with_capacity(steps * 7);
        for (i, p) in b.poses.iter().enumerate() {
            let q = [p[3], p[4], p[5], p[6]];
            let n = q.iter().map(|v| v * v).sum::<f64>().sqrt();
            if n.is_nan() || n <= 1e-12 || p.iter().any(|v| !v.is_finite()) {
                return bad(format!(
                    "body `{}` pose {i} is not valid: the position must be finite and the quaternion (qw, qx, qy, qz) \
                     not zero",
                    b.name
                ));
            }
            poses.extend([p[0], p[1], p[2]].map(|v| v as f32));
            poses.extend(q.map(|v| (v / n) as f32));
        }
        r.bodies.push(Body {
            name: b.name,
            shape,
            poses,
        });
    }
    for p in input.particles {
        if p.positions.len() != steps {
            return bad(format!(
                "particles `{}` have {} steps of positions for {steps} times",
                p.name,
                p.positions.len()
            ));
        }
        let count = p.positions.first().map_or(0, Vec::len);
        if count % 3 != 0 || p.positions.iter().any(|s| s.len() != count) {
            return bad(format!(
                "particles `{}` need the same number of x, y, z triples in every step",
                p.name
            ));
        }
        if count / 3 > MAX_PARTICLES {
            return bad(format!(
                "particles `{}` have {} per step; at most {MAX_PARTICLES}",
                p.name,
                count / 3
            ));
        }
        if p.radius.is_nan() || p.radius <= 0.0 {
            return bad(format!("particles `{}` need a positive radius", p.name));
        }
        r.particles.push(ParticleSet {
            name: p.name,
            radius: p.radius,
            positions: p
                .positions
                .into_iter()
                .map(|s| s.into_iter().map(|v| v as f32).collect())
                .collect(),
        });
    }
    check_series(path, &input.series)?;
    r.series = input.series;
    if r.bodies.is_empty() && r.particles.is_empty() && r.series.is_empty() {
        return bad("the result has no bodies, particles or series".into());
    }
    r.compute_bbox();
    Ok(r)
}

fn check_series(path: &Path, series: &[Series]) -> Result<(), ResultError> {
    if series.len() > MAX_SERIES {
        return Err(ResultError::format(
            path,
            format!("{} series; at most {MAX_SERIES}", series.len()),
        ));
    }
    for s in series {
        if s.x.len() != s.y.len() || s.x.is_empty() || s.x.len() > MAX_SERIES_POINTS {
            return Err(ResultError::format(
                path,
                format!(
                    "series `{}` needs as many x as y values, between 1 and {MAX_SERIES_POINTS} (it has {} and {})",
                    s.name,
                    s.x.len(),
                    s.y.len()
                ),
            ));
        }
    }
    Ok(())
}

/// `rel` joined to `dir`, when `rel` is relative and never climbs out with `..`.
fn inside(dir: &Path, rel: &str) -> Option<std::path::PathBuf> {
    let p = Path::new(rel);
    let ok = p
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    ok.then(|| dir.join(p))
}

/// Reads a CSV table as plot series: the first column is x, every other column one series. Headers may carry a
/// unit in brackets, such as `force [N]`. Lines starting with `#` are skipped; the separator is a comma,
/// semicolon or tab.
pub fn read_csv(path: &Path) -> Result<SimResult, ResultError> {
    let text = std::fs::read_to_string(path).map_err(|e| ResultError::io(path, e))?;
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    let header = lines
        .next()
        .ok_or_else(|| ResultError::format(path, "the table is empty"))?;
    let sep = [',', ';', '\t']
        .into_iter()
        .max_by_key(|c| header.matches(*c).count())
        .unwrap_or(',');
    let names: Vec<(String, String)> = header.split(sep).map(label_and_unit).collect();
    if names.len() < 2 {
        return Err(ResultError::format(
            path,
            "the table needs an x column and at least one y column",
        ));
    }
    if names.len() - 1 > MAX_SERIES {
        return Err(ResultError::format(
            path,
            format!("{} y columns; at most {MAX_SERIES}", names.len() - 1),
        ));
    }
    let mut cols: Vec<Vec<f64>> = vec![Vec::new(); names.len()];
    for (i, line) in lines.enumerate() {
        let cells: Vec<&str> = line.split(sep).collect();
        if cells.len() != names.len() {
            return Err(ResultError::format(
                path,
                format!(
                    "row {} has {} cells, the header {}",
                    i + 2,
                    cells.len(),
                    names.len()
                ),
            ));
        }
        for (c, cell) in cells.iter().enumerate() {
            let v = cell.trim().parse::<f64>().map_err(|_| {
                ResultError::format(
                    path,
                    format!("row {} has `{}`, which is not a number", i + 2, cell.trim()),
                )
            })?;
            cols[c].push(v);
        }
    }
    let mut r = SimResult::new();
    let (x_label, x_unit) = names[0].clone();
    for (c, (label, unit)) in names.iter().enumerate().skip(1) {
        r.series.push(Series {
            name: label.clone(),
            x_label: x_label.clone(),
            x_unit: x_unit.clone(),
            y_label: label.clone(),
            y_unit: unit.clone(),
            x: cols[0].clone(),
            y: cols[c].clone(),
        });
    }
    check_series(path, &r.series)?;
    Ok(r)
}

/// `force [N]` to ("force", "N"); `force` to ("force", "").
fn label_and_unit(cell: &str) -> (String, String) {
    let cell = cell.trim().trim_matches('"');
    match (cell.find('['), cell.rfind(']')) {
        (Some(a), Some(b)) if a < b => (
            cell[..a].trim().to_string(),
            cell[a + 1..b].trim().to_string(),
        ),
        _ => (cell.to_string(), String::new()),
    }
}

/// Reads a binary or ASCII STL file as an object of three vertices per triangle (unshared, so hard edges stay
/// hard). The role is `context`; callers change it.
pub fn read_stl(path: &Path) -> Result<Object, ResultError> {
    let data = std::fs::read(path).map_err(|e| ResultError::io(path, e))?;
    let positions = if is_binary_stl(&data) {
        let count = u32::from_le_bytes([data[80], data[81], data[82], data[83]]) as usize;
        if count > MAX_STL_TRIANGLES {
            return Err(ResultError::format(
                path,
                format!("{count} triangles; at most {MAX_STL_TRIANGLES}"),
            ));
        }
        let mut out = Vec::with_capacity(count * 9);
        for t in 0..count {
            let base = 84 + t * 50 + 12;
            for k in 0..9 {
                let o = base + k * 4;
                out.push(f32::from_le_bytes([
                    data[o],
                    data[o + 1],
                    data[o + 2],
                    data[o + 3],
                ]));
            }
        }
        out
    } else {
        let text = String::from_utf8_lossy(&data);
        let mut out = Vec::new();
        for line in text.lines() {
            let mut words = line.split_whitespace();
            if words.next() == Some("vertex") {
                for _ in 0..3 {
                    let v = words
                        .next()
                        .and_then(|w| w.parse::<f32>().ok())
                        .ok_or_else(|| {
                            ResultError::format(path, "a vertex line is not three numbers")
                        })?;
                    out.push(v);
                }
            }
        }
        if out.is_empty() || out.len() % 9 != 0 {
            return Err(ResultError::format(
                path,
                "not an STL file (no complete triangles)",
            ));
        }
        if out.len() / 9 > MAX_STL_TRIANGLES {
            return Err(ResultError::format(
                path,
                format!("more than {MAX_STL_TRIANGLES} triangles"),
            ));
        }
        out
    };
    if positions.iter().any(|v| !v.is_finite()) {
        return Err(ResultError::format(path, "a vertex is not a finite number"));
    }
    let n = positions.len() / 3;
    Ok(Object {
        name: path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default(),
        role: Role::Context,
        positions,
        triangles: (0..n as u32).collect(),
        strips: vec![],
        values: BTreeMap::new(),
        displacement: vec![],
    })
}

/// A binary STL is exactly 84 bytes plus 50 per triangle. ASCII files that start with `solid` but have that length
/// by chance are rare enough to read as binary, as other readers do.
fn is_binary_stl(data: &[u8]) -> bool {
    data.len() >= 84 && {
        let count = u32::from_le_bytes([data[80], data[81], data[82], data[83]]) as usize;
        count.checked_mul(50).and_then(|b| b.checked_add(84)) == Some(data.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn a_motion_result_reads_with_normalized_quaternions_and_mesh_bodies() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "arm.stl",
            "solid a\nfacet normal 0 0 1\nouter loop\nvertex 0 0 0\nvertex 1 0 0\nvertex 0 1 0\nendloop\nendfacet\nendsolid\n",
        );
        let p = write(
            tmp.path(),
            "result.json",
            r#"{"format":"physical-sim-result","version":1,"times":[0,0.5],
                "bodies":[{"name":"box","shape":{"type":"box","size":[1,2,3]},"poses":[[0,0,0,2,0,0,0],[1,0,0,1,0,0,0]]},
                          {"name":"arm","shape":{"type":"mesh","path":"arm.stl"},"poses":[[0,0,0,1,0,0,0],[0,0,1,1,0,0,0]]}],
                "particles":[{"name":"sand","radius":0.01,"positions":[[0,0,0,1,1,1],[0,0,1,1,1,2]]}],
                "series":[{"name":"height","x_label":"time","x_unit":"s","y_label":"z","y_unit":"m","x":[0,0.5],"y":[0,1]}]}"#,
        );
        let r = read_json(&p).unwrap();
        assert_eq!(r.times, vec![0.0, 0.5]);
        assert_eq!(r.bodies[0].poses[3], 1.0, "the quaternion is normalized");
        assert_eq!(r.bodies[1].shape, Shape::Mesh { object: 0 });
        assert_eq!(r.objects[0].role, Role::Body);
        assert_eq!(r.particles[0].positions[1].len(), 6);
        assert_eq!(r.series[0].y_unit, "m");
    }

    #[test]
    fn a_wrong_motion_result_says_what_is_wrong() {
        let tmp = tempfile::tempdir().unwrap();
        for (body, want) in [
            (r#"{"format":"x","version":1}"#, "`format`"),
            (
                r#"{"format":"physical-sim-result","version":1,"times":[0,1],"bodies":[{"name":"b","shape":{"type":"sphere","radius":1},"poses":[[0,0,0,1,0,0,0]]}]}"#,
                "1 poses for 2 times",
            ),
            (
                r#"{"format":"physical-sim-result","version":1,"bodies":[{"name":"b","shape":{"type":"sphere","radius":1},"poses":[[0,0,0,0,0,0,0]]}]}"#,
                "quaternion",
            ),
            (
                r#"{"format":"physical-sim-result","version":1,"bodies":[{"name":"b","shape":{"type":"mesh","path":"../x.stl"},"poses":[[0,0,0,1,0,0,0]]}]}"#,
                "inside the JSON's folder",
            ),
            (
                r#"{"format":"physical-sim-result","version":1}"#,
                "no bodies",
            ),
            (
                r#"{"format":"physical-sim-result","version":1,"surprise":1}"#,
                "surprise",
            ),
        ] {
            let p = write(tmp.path(), "r.json", body);
            let err = read_json(&p).unwrap_err().to_string();
            assert!(err.contains(want), "{body}: {err}");
        }
    }

    #[test]
    fn csv_columns_become_series_with_units() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write(
            tmp.path(),
            "f.csv",
            "# from the run\ndisplacement [mm];force [N];stiff [N/mm]\n0;0;0\n1;10;10\n",
        );
        let r = read_csv(&p).unwrap();
        assert_eq!(r.series.len(), 2);
        assert_eq!(
            (r.series[0].x_label.as_str(), r.series[0].x_unit.as_str()),
            ("displacement", "mm")
        );
        assert_eq!(r.series[1].y, vec![0.0, 10.0]);
        let bad = write(tmp.path(), "b.csv", "x,y\n1,a\n");
        assert!(
            read_csv(&bad)
                .unwrap_err()
                .to_string()
                .contains("not a number")
        );
    }

    #[test]
    fn binary_and_ascii_stl_read_the_same_triangle() {
        let tmp = tempfile::tempdir().unwrap();
        let mut b = vec![0u8; 80];
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&[0u8; 12]);
        for v in [0f32, 0., 0., 1., 0., 0., 0., 1., 0.] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend_from_slice(&[0u8; 2]);
        let bin = tmp.path().join("t.stl");
        std::fs::write(&bin, &b).unwrap();
        let ascii = write(
            tmp.path(),
            "a.stl",
            "solid t\n facet normal 0 0 1\n  outer loop\n   vertex 0 0 0\n   vertex 1 0 0\n   vertex 0 1 0\n  endloop\n endfacet\nendsolid t\n",
        );
        let (x, y) = (read_stl(&bin).unwrap(), read_stl(&ascii).unwrap());
        assert_eq!(x.positions, y.positions);
        assert_eq!(x.triangles, vec![0, 1, 2]);
    }
}
