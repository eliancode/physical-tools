//! Preview data for the 3D viewer: G-code becomes layers of extrusion paths, an STL becomes triangles. Both are
//! cut into pages of JSON small enough for one MCP tool result (the viewer fetches them one by one).
//!
//! G-code is read in one linear pass with no regex. Reads OrcaSlicer output for the Elegoo CC2 (`;LAYER_CHANGE`,
//! `;Z:`, `;TYPE:`, `; EXECUTABLE_BLOCK_END`), and falls back to starting a layer at each new Z when the file has no
//! layer comments. Points are thinned to 0.3 mm and rounded to 0.01 mm before they leave this module.

use serde::Serialize;
use serde_json::{Value, json};

/// Elegoo Centauri Carbon 2 build plate in mm.
pub const BED_MM: (f64, f64) = (256.0, 256.0);

/// Target size of one G-code page in JSON bytes (the MCP result limit is ~200 KB).
const PAGE_BUDGET: usize = 180_000;
/// Points closer than this to the previous kept point are dropped (extrusion paths only).
const MIN_POINT_GAP_MM: f64 = 0.3;
/// Triangles per STL page.
/// About 190 KB of JSON per page at 0.01 mm rounding.
const TRIANGLES_PER_PAGE: usize = 2500;

#[derive(Debug, thiserror::Error)]
pub enum PreviewError {
    #[error("bad input: {0}")]
    BadInput(String),
    #[error("page {0} does not exist (there are {1})")]
    NoSuchPage(usize, usize),
}

/// What a path is, for colouring in the viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PathType {
    Wall,
    Infill,
    Support,
    Travel,
    Other,
}

impl PathType {
    /// The lowercase name used in the JSON (`"wall"`, `"infill"`, ...).
    pub fn name(self) -> &'static str {
        match self {
            PathType::Wall => "wall",
            PathType::Infill => "infill",
            PathType::Support => "support",
            PathType::Travel => "travel",
            PathType::Other => "other",
        }
    }
}

/// One continuous polyline of a single type, in mm on the bed.
#[derive(Debug, Clone, PartialEq)]
pub struct Path {
    pub t: PathType,
    pub pts: Vec<[f64; 2]>,
}

/// One printed layer. `index` counts the kept layers from 0.
#[derive(Debug, Clone, PartialEq)]
pub struct Layer {
    pub index: usize,
    pub z: f64,
    pub paths: Vec<Path>,
}

/// Parse G-code into layers of extrusion paths and travel moves, decimated and rounded as the pages are.
pub fn parse_gcode_layers(gcode: &str) -> Vec<Layer> {
    let mut p = Parser::new(gcode.contains(";LAYER_CHANGE"));
    for line in gcode.lines() {
        if !p.line(line) {
            break;
        }
    }
    p.finish()
}

/// Parse G-code and return page `page` (0-based) as the viewer's JSON.
pub fn gcode_page(gcode: &str, page: usize) -> Result<Value, PreviewError> {
    pick(gcode_pages(gcode), page)
}

/// Parse G-code once and return every page of the viewer's JSON, in order.
pub fn gcode_pages(gcode: &str) -> Vec<Value> {
    let layers = parse_gcode_layers(gcode);
    let values: Vec<Value> = layers.iter().map(layer_json).collect();
    let sizes: Vec<usize> = values
        .iter()
        .map(|v| serde_json::to_vec(v).map_or(0, |v| v.len()))
        .collect();

    // Greedy grouping: whole layers per page; a layer bigger than the budget goes alone.
    let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
    let mut start = 0;
    let mut used = 0;
    for (i, size) in sizes.iter().enumerate() {
        if i > start && used + size + 1 > PAGE_BUDGET {
            groups.push(start..i);
            start = i;
            used = 0;
        }
        used += size + 1;
    }
    groups.push(start..layers.len());

    let pages = groups.len();
    groups
        .into_iter()
        .enumerate()
        .map(|(page, range)| {
            json!({
                "kind": "gcode",
                "page": page,
                "next_page": next_page(page, pages),
                "layer_count": layers.len(),
                "bed": { "x": BED_MM.0 as u32, "y": BED_MM.1 as u32 },
                "layers": values[range].to_vec(),
            })
        })
        .collect()
}

/// Parse an STL (binary or ASCII) and return page `page` (0-based) of its triangles as the viewer's JSON.
pub fn stl_page(stl: &[u8], page: usize) -> Result<Value, PreviewError> {
    pick(stl_pages(stl)?, page)
}

/// Parse an STL once and return every page of the viewer's JSON, in order.
pub fn stl_pages(stl: &[u8]) -> Result<Vec<Value>, PreviewError> {
    let tris = parse_stl(stl)?;
    let count = tris.len();
    let pages = count.div_ceil(TRIANGLES_PER_PAGE).max(1);
    let (min, max) = bbox(&tris);
    Ok((0..pages)
        .map(|page| {
            let start = page * TRIANGLES_PER_PAGE;
            let end = (start + TRIANGLES_PER_PAGE).min(count);
            let mut positions = Vec::with_capacity((end - start) * 9);
            for tri in &tris[start..end] {
                for v in tri {
                    for c in v {
                        positions.push(round_to(*c, 100.0));
                    }
                }
            }
            json!({
                "kind": "model",
                "page": page,
                "next_page": next_page(page, pages),
                "triangle_count": count,
                "bed": { "x": BED_MM.0 as u32, "y": BED_MM.1 as u32 },
                "bbox": { "min": min, "max": max },
                "positions": positions,
            })
        })
        .collect())
}

fn pick(mut pages: Vec<Value>, page: usize) -> Result<Value, PreviewError> {
    let n = pages.len();
    if page >= n {
        return Err(PreviewError::NoSuchPage(page, n));
    }
    Ok(pages.swap_remove(page))
}

fn next_page(page: usize, pages: usize) -> Option<usize> {
    (page + 1 < pages).then_some(page + 1)
}

/// Round to a grid and drop the sign of zero (so JSON never shows `-0.0`).
fn round_to(v: f64, scale: f64) -> f64 {
    (v * scale).round() / scale + 0.0
}

fn layer_json(layer: &Layer) -> Value {
    let paths: Vec<Value> = layer
        .paths
        .iter()
        .map(|p| {
            let mut flat = Vec::with_capacity(p.pts.len() * 2);
            for [x, y] in &p.pts {
                flat.push(*x);
                flat.push(*y);
            }
            json!({ "t": p.t.name(), "pts": flat })
        })
        .collect();
    json!({
        "index": layer.index,
        "z": round_to(layer.z, 1000.0),
        "paths": paths,
    })
}

/// Classify an Orca `;TYPE:` name.
fn classify(name: &str) -> PathType {
    let lower = name.to_ascii_lowercase();
    if lower.contains("wall") || lower.contains("bridge") {
        PathType::Wall
    } else if lower.contains("infill") || lower.contains("surface") {
        PathType::Infill
    } else if lower.contains("support") {
        PathType::Support
    } else {
        PathType::Other
    }
}

/// Coordinates of one G-code motion line; absent words are `None`.
#[derive(Default)]
struct Words {
    x: Option<f64>,
    y: Option<f64>,
    z: Option<f64>,
    e: Option<f64>,
}

struct Parser {
    /// The file marks layers with `;LAYER_CHANGE`; otherwise a layer starts at each new Z.
    comment_layers: bool,
    abs_xyz: bool,
    abs_e: bool,
    pos: [f64; 3],
    e: f64,
    kind: PathType,
    layers: Vec<Layer>,
    open: Option<Path>,
}

impl Parser {
    fn new(comment_layers: bool) -> Self {
        Parser {
            comment_layers,
            abs_xyz: true,
            abs_e: true,
            pos: [0.0; 3],
            e: 0.0,
            kind: PathType::Other,
            layers: Vec::new(),
            open: None,
        }
    }

    /// Handle one line. Returns false at the end-of-print marker.
    fn line(&mut self, line: &str) -> bool {
        let t = line.trim().trim_start_matches('\u{FEFF}');
        if let Some(comment) = t.strip_prefix(';') {
            return self.comment(comment.trim());
        }
        let code = match t.find(';') {
            Some(i) => &t[..i],
            None => t,
        };
        let mut tokens = code.split_ascii_whitespace();
        let Some(cmd) = tokens.next() else {
            return true;
        };
        let mut chars = cmd.chars();
        let Some(letter) = chars.next() else {
            return true;
        };
        let number = chars.as_str().parse::<u32>().ok();
        match (letter.to_ascii_uppercase(), number) {
            ('G', Some(0..=3)) => {
                let w = words(tokens);
                self.motion(w);
            }
            ('G', Some(90)) => self.abs_xyz = true,
            ('G', Some(91)) => self.abs_xyz = false,
            ('G', Some(92)) => {
                let w = words(tokens);
                let any = w.x.is_some() || w.y.is_some() || w.z.is_some() || w.e.is_some();
                if !any || w.x.is_some() {
                    self.pos[0] = w.x.unwrap_or(0.0);
                }
                if !any || w.y.is_some() {
                    self.pos[1] = w.y.unwrap_or(0.0);
                }
                if !any || w.z.is_some() {
                    self.pos[2] = w.z.unwrap_or(0.0);
                }
                if !any || w.e.is_some() {
                    self.e = w.e.unwrap_or(0.0);
                }
            }
            ('M', Some(82)) => self.abs_e = true,
            ('M', Some(83)) => self.abs_e = false,
            _ => {}
        }
        true
    }

    /// Handle a comment line (without the `;`). Returns false at the end-of-print marker.
    fn comment(&mut self, c: &str) -> bool {
        if c.starts_with("EXECUTABLE_BLOCK_END") {
            return false;
        }
        if let Some(name) = c.strip_prefix("TYPE:") {
            self.kind = classify(name.trim());
        } else if c.starts_with("LAYER_CHANGE") {
            if self.comment_layers {
                self.close_path();
                self.layers.push(Layer {
                    index: 0,
                    z: self.pos[2],
                    paths: Vec::new(),
                });
            }
        } else if let Some(z) = c
            .strip_prefix("Z:")
            .and_then(|z| z.trim().parse::<f64>().ok())
            .filter(|z| z.is_finite())
            && self.comment_layers
            && let Some(last) = self.layers.last_mut()
        {
            last.z = z;
        }
        true
    }

    fn motion(&mut self, w: Words) {
        let old = self.pos;
        let old_e = self.e;
        let mut new = old;
        for (axis, word) in [(0, w.x), (1, w.y), (2, w.z)] {
            if let Some(v) = word {
                new[axis] = if self.abs_xyz { v } else { old[axis] + v };
            }
        }
        let mut de = 0.0;
        if let Some(v) = w.e {
            let new_e = if self.abs_e { v } else { old_e + v };
            de = new_e - old_e;
            self.e = new_e;
        }
        self.pos = new;

        let moved_xy = (new[0] - old[0]).abs() > 1e-9 || (new[1] - old[1]).abs() > 1e-9;
        if !moved_xy {
            return;
        }
        if de > 0.0 {
            self.extrude(old, new);
        } else {
            self.travel(old, new);
        }
    }

    fn extrude(&mut self, from: [f64; 3], to: [f64; 3]) {
        if !self.comment_layers {
            let same_z = self
                .layers
                .last()
                .is_some_and(|l| (l.z - to[2]).abs() < 1e-6);
            if !same_z {
                self.close_path();
                self.layers.push(Layer {
                    index: 0,
                    z: to[2],
                    paths: Vec::new(),
                });
            }
        }
        // Moves before the first layer (start G-code) are dropped.
        if self.layers.is_empty() {
            return;
        }
        let kind = self.kind;
        let to_xy = [to[0], to[1]];
        match &mut self.open {
            Some(path) if path.t == kind => path.pts.push(to_xy),
            _ => {
                self.close_path();
                self.open = Some(Path {
                    t: kind,
                    pts: vec![[from[0], from[1]], to_xy],
                });
            }
        }
    }

    fn travel(&mut self, from: [f64; 3], to: [f64; 3]) {
        if self.layers.is_empty() {
            return;
        }
        self.close_path();
        let path = Path {
            t: PathType::Travel,
            pts: vec![[from[0], from[1]], [to[0], to[1]]],
        };
        self.push(path);
    }

    fn close_path(&mut self) {
        if let Some(path) = self.open.take() {
            self.push(path);
        }
    }

    fn push(&mut self, path: Path) {
        let path = thin(path);
        if let Some(layer) = self.layers.last_mut() {
            layer.paths.push(path);
        }
    }

    fn finish(mut self) -> Vec<Layer> {
        self.close_path();
        // Trailing layers with nothing but travel (end sequence) are not part of the print.
        while self
            .layers
            .last()
            .is_some_and(|l| l.paths.iter().all(|p| p.t == PathType::Travel))
        {
            self.layers.pop();
        }
        for (i, layer) in self.layers.iter_mut().enumerate() {
            layer.index = i;
        }
        self.layers
    }
}

/// Parse the X/Y/Z/E words of a motion or G92 line. Non-finite values are ignored.
fn words<'a>(tokens: impl Iterator<Item = &'a str>) -> Words {
    let mut w = Words::default();
    for tok in tokens {
        let mut chars = tok.chars();
        let Some(letter) = chars.next() else {
            continue;
        };
        let Ok(v) = chars.as_str().parse::<f64>() else {
            continue;
        };
        if !v.is_finite() {
            continue;
        }
        match letter.to_ascii_uppercase() {
            'X' => w.x = Some(v),
            'Y' => w.y = Some(v),
            'Z' => w.z = Some(v),
            'E' => w.e = Some(v),
            _ => {}
        }
    }
    w
}

/// Thin a path for the viewer: extrusion points closer than 0.3 mm to the previous kept point go (the last point
/// always stays), then every coordinate is rounded to 0.01 mm. Travel keeps its two ends.
fn thin(path: Path) -> Path {
    let pts = if path.t == PathType::Travel || path.pts.len() <= 2 {
        path.pts
    } else {
        let n = path.pts.len();
        let mut kept = vec![path.pts[0]];
        for (i, p) in path.pts.iter().enumerate().skip(1) {
            let last = kept[kept.len() - 1];
            let dist = ((p[0] - last[0]).powi(2) + (p[1] - last[1]).powi(2)).sqrt();
            if i == n - 1 || dist >= MIN_POINT_GAP_MM {
                kept.push(*p);
            }
        }
        kept
    };
    Path {
        t: path.t,
        pts: pts
            .into_iter()
            .map(|[x, y]| [round_to(x, 100.0), round_to(y, 100.0)])
            .collect(),
    }
}

type Tri = [[f64; 3]; 3];

fn parse_stl(stl: &[u8]) -> Result<Vec<Tri>, PreviewError> {
    if stl.len() < 84 {
        return Err(PreviewError::BadInput(format!(
            "STL is {} bytes, too short for a header",
            stl.len()
        )));
    }
    let count = u32::from_le_bytes([stl[80], stl[81], stl[82], stl[83]]) as u64;
    let binary_len = 84 + 50 * count;
    if binary_len == stl.len() as u64 {
        parse_binary(stl, count as usize)
    } else if stl.starts_with(b"solid") {
        parse_ascii(stl)
    } else {
        Err(PreviewError::BadInput(format!(
            "STL is neither binary (84 + 50 x {count} = {binary_len} bytes, file has {}) nor ASCII (no leading \"solid\")",
            stl.len()
        )))
    }
}

fn parse_binary(stl: &[u8], count: usize) -> Result<Vec<Tri>, PreviewError> {
    let mut tris = Vec::with_capacity(count);
    for rec in stl[84..].as_chunks::<50>().0 {
        let mut floats = [0.0f64; 9];
        for (i, f) in floats.iter_mut().enumerate() {
            // Skip the 12-byte normal at the start of each record.
            let at = 12 + i * 4;
            let v = f32::from_le_bytes([rec[at], rec[at + 1], rec[at + 2], rec[at + 3]]) as f64;
            if !v.is_finite() {
                return Err(PreviewError::BadInput(
                    "STL has a non-finite coordinate".into(),
                ));
            }
            *f = v;
        }
        tris.push([
            [floats[0], floats[1], floats[2]],
            [floats[3], floats[4], floats[5]],
            [floats[6], floats[7], floats[8]],
        ]);
    }
    Ok(tris)
}

fn parse_ascii(stl: &[u8]) -> Result<Vec<Tri>, PreviewError> {
    let text = std::str::from_utf8(stl)
        .map_err(|_| PreviewError::BadInput("ASCII STL is not valid UTF-8".into()))?;
    let mut verts: Vec<[f64; 3]> = Vec::new();
    let mut tokens = text.split_ascii_whitespace();
    while let Some(tok) = tokens.next() {
        if tok != "vertex" {
            continue;
        }
        let mut v = [0.0f64; 3];
        for c in &mut v {
            let raw = tokens
                .next()
                .ok_or_else(|| PreviewError::BadInput("ASCII STL ends inside a vertex".into()))?;
            *c = raw
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())
                .ok_or_else(|| PreviewError::BadInput(format!("bad vertex coordinate {raw:?}")))?;
        }
        verts.push(v);
    }
    if !verts.len().is_multiple_of(3) {
        return Err(PreviewError::BadInput(format!(
            "ASCII STL has {} vertices, not a multiple of 3",
            verts.len()
        )));
    }
    Ok(verts.as_chunks::<3>().0.to_vec())
}

/// Bounding box over all triangles, rounded to 0.001 mm. An empty model gives a zero box.
fn bbox(tris: &[Tri]) -> ([f64; 3], [f64; 3]) {
    let mut min = [f64::INFINITY; 3];
    let mut max = [f64::NEG_INFINITY; 3];
    for v in tris.iter().flatten() {
        for axis in 0..3 {
            min[axis] = min[axis].min(v[axis]);
            max[axis] = max[axis].max(v[axis]);
        }
    }
    if tris.is_empty() {
        return ([0.0; 3], [0.0; 3]);
    }
    (
        min.map(|v| round_to(v, 1000.0)),
        max.map(|v| round_to(v, 1000.0)),
    )
}
