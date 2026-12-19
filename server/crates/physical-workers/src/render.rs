//! Draws the plate of a project 3MF, on the CPU.
//!
//! OrcaSlicer can render the plate too, but only with a display, which a background service does not have. The mesh
//! is in the project either way, so the picture is drawn from that: same view and colour as Orca's.

use image::imageops::FilterType;
use image::{Rgba, RgbaImage};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use std::collections::HashMap;
use std::io::{BufReader, Read, Seek};
use std::path::Path;
use zip::ZipArchive;

type V3 = [f32; 3];
pub(crate) type Triangle = [V3; 3];
/// A 3MF transform: three rows of the linear part, then the translation.
type Transform = [f32; 12];

const ROOT: &str = "3D/3dmodel.model";
const IDENTITY: Transform = [1., 0., 0., 0., 1., 0., 0., 0., 1., 0., 0., 0.];
/// Components may nest; a file that nests deeper (or in a circle) is refused.
const MAX_DEPTH: usize = 8;
/// Limits on what a project may unpack to, so a hostile model cannot exhaust the server's memory.
const MAX_XML_BYTES: u64 = 2 << 30;
const MAX_TRIANGLES: usize = 20_000_000;
/// The picture is drawn this much larger and scaled down, which smooths the edges.
const OVERSAMPLE: u32 = 4;
/// Space around the part, as a share of the picture.
const MARGIN: f32 = 0.06;
/// Orca's default filament colour, readable on the printer's dark screen whatever filament is loaded.
const COLOR: V3 = [242., 117., 78.];

#[derive(Default)]
struct Object {
    /// False for modifiers and support blockers, which do not print.
    solid: bool,
    vertices: Vec<V3>,
    triangles: Vec<[u32; 3]>,
    components: Vec<Placed>,
}

/// An object placed somewhere: a component of another object, or an item on the plate.
struct Placed {
    /// The file the object is in, when not the same one.
    path: Option<String>,
    id: String,
    transform: Transform,
}

#[derive(Default)]
struct ModelFile {
    objects: HashMap<String, Object>,
    items: Vec<Placed>,
}

/// Every printed triangle of the project, in plate coordinates (millimetres, z up).
pub(crate) fn triangles(project: &Path) -> Result<Vec<Triangle>, String> {
    let file = std::fs::File::open(project).map_err(|e| format!("no project 3MF: {e}"))?;
    let mut zip =
        ZipArchive::new(file).map_err(|e| format!("the project 3MF is unreadable: {e}"))?;
    let root = parse(&mut zip, ROOT)?;
    let mut files = HashMap::from([(ROOT.to_owned(), root)]);
    // Components name the files their meshes are in.
    let mut wanted: Vec<String> = referenced(&files[ROOT]);
    while let Some(path) = wanted.pop() {
        if files.contains_key(&path) {
            continue;
        }
        let model = parse(&mut zip, &path)?;
        wanted.extend(referenced(&model));
        files.insert(path, model);
    }
    let mut out = Vec::new();
    for item in &files[ROOT].items {
        place(&files, ROOT, item, &[], &mut out)?;
    }
    if out.is_empty() {
        return Err("the project 3MF has no mesh on the plate".into());
    }
    Ok(out)
}

fn referenced(model: &ModelFile) -> Vec<String> {
    let components = model.objects.values().flat_map(|o| &o.components);
    components
        .chain(&model.items)
        .filter_map(|p| p.path.clone())
        .collect()
}

fn place(
    files: &HashMap<String, ModelFile>,
    file: &str,
    placed: &Placed,
    outer: &[Transform],
    out: &mut Vec<Triangle>,
) -> Result<(), String> {
    if outer.len() >= MAX_DEPTH {
        return Err("the project 3MF nests its objects too deeply".into());
    }
    let file = placed.path.as_deref().unwrap_or(file);
    let object = files
        .get(file)
        .and_then(|f| f.objects.get(&placed.id))
        .ok_or_else(|| format!("the project 3MF has no object {} in {file}", placed.id))?;
    if !object.solid {
        return Ok(());
    }
    // Innermost first.
    let mut transforms = vec![placed.transform];
    transforms.extend_from_slice(outer);
    if out.len() + object.triangles.len() > MAX_TRIANGLES {
        return Err(format!("the model has over {MAX_TRIANGLES} triangles"));
    }
    for t in &object.triangles {
        let mut corners = [[0.; 3]; 3];
        for (corner, index) in corners.iter_mut().zip(t) {
            let v = object
                .vertices
                .get(*index as usize)
                .ok_or("a triangle of the project 3MF has no such vertex")?;
            *corner = transforms.iter().fold(*v, |v, t| apply(t, v));
        }
        if corners.iter().flatten().all(|c| c.is_finite()) {
            out.push(corners);
        }
    }
    for c in &object.components {
        place(files, file, c, &transforms, out)?;
    }
    Ok(())
}

fn apply(t: &Transform, v: V3) -> V3 {
    std::array::from_fn(|i| v[0] * t[i] + v[1] * t[3 + i] + v[2] * t[6 + i] + t[9 + i])
}

fn parse<R: Read + Seek>(zip: &mut ZipArchive<R>, path: &str) -> Result<ModelFile, String> {
    let entry = zip
        .by_name(path)
        .map_err(|_| format!("the project 3MF has no {path}"))?;
    let mut xml = Reader::from_reader(BufReader::new(entry.take(MAX_XML_BYTES)));
    let mut model = ModelFile::default();
    let mut current: Option<(String, Object)> = None;
    let mut buf = Vec::new();
    let bad = |what: &str| format!("{path} in the project 3MF is malformed: {what}");
    loop {
        buf.clear();
        let event = xml
            .read_event_into(&mut buf)
            .map_err(|e| bad(&e.to_string()))?;
        let (tag, empty) = match &event {
            Event::Start(tag) => (tag, false),
            Event::Empty(tag) => (tag, true),
            Event::End(tag) if tag.local_name().as_ref() == b"object" => {
                if let Some((id, object)) = current.take() {
                    model.objects.insert(id, object);
                }
                continue;
            }
            Event::Eof => break,
            _ => continue,
        };
        match (tag.local_name().as_ref(), current.as_mut()) {
            (b"object", _) if !empty => {
                let kind = attr(tag, b"type");
                let object = Object {
                    solid: kind.is_none_or(|k| k == "model"),
                    ..Object::default()
                };
                current = Some((attr(tag, b"id").ok_or_else(|| bad("object"))?, object));
            }
            (b"vertex", Some((_, object))) => {
                let v = numbers(tag, [b"x", b"y", b"z"]).ok_or_else(|| bad("vertex"))?;
                object.vertices.push(v);
            }
            (b"triangle", Some((_, object))) => {
                let t = numbers(tag, [b"v1", b"v2", b"v3"]).ok_or_else(|| bad("triangle"))?;
                object.triangles.push(t);
            }
            (b"component", Some((_, object))) => object
                .components
                .push(placed(tag).ok_or_else(|| bad("component"))?),
            (b"item", _) if attr(tag, b"printable").as_deref() != Some("0") => {
                model.items.push(placed(tag).ok_or_else(|| bad("item"))?);
            }
            _ => {}
        }
    }
    Ok(model)
}

fn attr(tag: &BytesStart, name: &[u8]) -> Option<String> {
    tag.attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref() == name)
        .and_then(|a| Some(a.unescape_value().ok()?.into_owned()))
}

/// Three numeric attributes, in one pass: a model has millions of these.
fn numbers<T: std::str::FromStr + Copy>(tag: &BytesStart, names: [&[u8]; 3]) -> Option<[T; 3]> {
    let mut found = [None; 3];
    for a in tag.attributes().with_checks(false).flatten() {
        if let Some(i) = names.iter().position(|n| *n == a.key.as_ref()) {
            found[i] = std::str::from_utf8(&a.value).ok()?.trim().parse().ok();
        }
    }
    Some([found[0]?, found[1]?, found[2]?])
}

fn placed(tag: &BytesStart) -> Option<Placed> {
    let transform = match attr(tag, b"transform") {
        None => IDENTITY,
        Some(text) => {
            let values: Result<Vec<f32>, _> = text.split_whitespace().map(str::parse).collect();
            values.ok()?.try_into().ok()?
        }
    };
    Some(Placed {
        path: attr(tag, b"path").map(|p| p.trim_start_matches('/').to_owned()),
        id: attr(tag, b"objectid")?,
        transform,
    })
}

/// Draw the triangles from the front left and above, filling a transparent `width` x `height` picture.
pub(crate) fn draw(triangles: &[Triangle], width: u32, height: u32) -> RgbaImage {
    let (w, h) = (width * OVERSAMPLE, height * OVERSAMPLE);
    // The camera looks from (-1, -1, 1) with z up: the picture's right, its up, and towards the viewer.
    let right = normalize([1., -1., 0.]);
    let toward = normalize([-1., -1., 1.]);
    let up = cross(toward, right);
    let light = normalize([-0.35, -1., 1.6]);

    let view = |v: V3| [dot(v, right), dot(v, up), dot(v, toward)];
    let (mut low, mut high) = ([f32::MAX; 2], [f32::MIN; 2]);
    for v in triangles.iter().flatten() {
        let p = view(*v);
        for i in 0..2 {
            low[i] = low[i].min(p[i]);
            high[i] = high[i].max(p[i]);
        }
    }
    let room = 1. - 2. * MARGIN;
    let scale = (w as f32 * room / (high[0] - low[0]).max(1e-3))
        .min(h as f32 * room / (high[1] - low[1]).max(1e-3));
    let to_pixel = |v: V3| {
        let p = view(v);
        [
            w as f32 / 2. + (p[0] - (low[0] + high[0]) / 2.) * scale,
            h as f32 / 2. - (p[1] - (low[1] + high[1]) / 2.) * scale,
            p[2],
        ]
    };

    let mut picture = RgbaImage::new(w, h);
    let mut depth = vec![f32::MIN; (w * h) as usize];
    for t in triangles {
        let normal = normalize(cross(sub(t[1], t[0]), sub(t[2], t[0])));
        let [a, b, c] = t.map(to_pixel);
        let area = edge(a, b, c);
        if area.abs() < 1e-9 {
            continue;
        }
        // Some meshes have flipped faces; light the side that is seen.
        let facing = if dot(normal, toward) < 0. { -1. } else { 1. };
        let shade = 0.38 + 0.62 * (dot(normal, light) * facing).max(0.);
        let color = COLOR.map(|c| (c * shade) as u8);

        let span = |i: usize, size: u32| {
            let from = a[i].min(b[i]).min(c[i]).floor().max(0.) as u32;
            let to = a[i].max(b[i]).max(c[i]).ceil().min(size as f32) as u32;
            from..to
        };
        for y in span(1, h) {
            for x in span(0, w) {
                let p = [x as f32 + 0.5, y as f32 + 0.5, 0.];
                let (wa, wb, wc) = (
                    edge(b, c, p) / area,
                    edge(c, a, p) / area,
                    edge(a, b, p) / area,
                );
                if wa < 0. || wb < 0. || wc < 0. {
                    continue;
                }
                let z = wa * a[2] + wb * b[2] + wc * c[2];
                let seen = &mut depth[(y * w + x) as usize];
                if z > *seen {
                    *seen = z;
                    picture.put_pixel(x, y, Rgba([color[0], color[1], color[2], 255]));
                }
            }
        }
    }
    image::imageops::resize(&picture, width, height, FilterType::Triangle)
}

/// Twice the signed area of a, b, p in the picture.
fn edge(a: V3, b: V3, p: V3) -> f32 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

fn sub(a: V3, b: V3) -> V3 {
    std::array::from_fn(|i| a[i] - b[i])
}

fn dot(a: V3, b: V3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize(v: V3) -> V3 {
    let length = dot(v, v).sqrt().max(1e-12);
    v.map(|c| c / length)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    /// A project as Orca writes it: the mesh in a file of its own, and a modifier that does not print.
    pub(crate) fn project(dir: &Path) -> std::path::PathBuf {
        let root = r#"<model xmlns:p="x"><resources><object id="2" type="model"><components>
            <component p:path="/3D/Objects/a.model" objectid="1" transform="1 0 0 0 1 0 0 0 1 5 0 0"/>
            <component p:path="/3D/Objects/a.model" objectid="7"/></components></object></resources>
            <build><item objectid="2" transform="2 0 0 0 2 0 0 0 2 100 100 0" printable="1"/>
            <item objectid="404" printable="0"/></build></model>"#;
        let tetrahedron = r#"<mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="10" y="0" z="0"/>
            <vertex x="0" y="10" z="0"/><vertex x="0" y="0" z="10"/></vertices><triangles>
            <triangle v1="0" v2="2" v3="1"/><triangle v1="0" v2="1" v3="3"/>
            <triangle v1="0" v2="3" v3="2"/><triangle v1="1" v2="2" v3="3"/></triangles></mesh>"#;
        let mesh = format!(
            r#"<model><resources><object id="1" type="model">{tetrahedron}</object>
            <object id="7" type="other">{tetrahedron}</object></resources></model>"#
        );
        let path = dir.join("project.3mf");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for (name, text) in [(ROOT, root), ("3D/Objects/a.model", &mesh)] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        path
    }

    #[test]
    fn reads_the_printed_mesh_where_it_is_on_the_plate() {
        let dir = tempfile::tempdir().unwrap();
        let found = triangles(&project(dir.path())).unwrap();
        assert_eq!(found.len(), 4, "the modifier is left out");
        // (10, 0, 0), moved by the component (+5), then doubled and moved by the item.
        assert_eq!(found[0][2], [130., 100., 0.]);
    }

    #[test]
    fn the_part_fills_the_picture_on_a_transparent_ground() {
        let dir = tempfile::tempdir().unwrap();
        let found = triangles(&project(dir.path())).unwrap();
        for (w, h) in [(144, 144), (230, 110)] {
            let picture = draw(&found, w, h);
            assert_eq!(picture.dimensions(), (w, h));
            assert_eq!(picture.get_pixel(0, 0)[3], 0);
            let rows: Vec<u32> = (0..h)
                .filter(|y| (0..w).any(|x| picture.get_pixel(x, *y)[3] > 200))
                .collect();
            let columns = (0..w).filter(|x| (0..h).any(|y| picture.get_pixel(*x, y)[3] > 200));
            assert!(rows.len() as u32 > h * 3 / 4 || columns.count() as u32 > w * 3 / 4);
        }
    }
}
