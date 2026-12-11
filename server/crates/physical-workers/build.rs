use serde_json::Value;
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

const QUALITY_ORDER: &[(&str, &str)] = &[
    ("fine", "Quality::Fine"),
    ("optimal", "Quality::Optimal"),
    ("standard", "Quality::Standard"),
    ("strength", "Quality::Strength"),
    ("draft", "Quality::Draft"),
    ("extra_draft", "Quality::ExtraDraft"),
];

const MATERIAL_ORDER: &[&str] = &[
    "PLA", "PETG", "ABS", "ASA", "TPU", "PLA-CF", "PETG-CF", "PA-CF",
];

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let presets_dir = manifest_dir.join("../../presets");
    println!("cargo:rerun-if-changed={}", presets_dir.display());

    let manifest_path = presets_dir.join("manifest.json");
    println!("cargo:rerun-if-changed={}", manifest_path.display());
    let bed_types = read_bed_types(&manifest_path);

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let zip_path = out_dir.join("presets.zip");
    let mut zip = ZipWriter::new(File::create(&zip_path).expect("create presets.zip"));
    let opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .last_modified_time(DateTime::default());

    let mut family_dirs: Vec<PathBuf> = fs::read_dir(&presets_dir)
        .expect("read presets dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    family_dirs.sort();

    let mut index = String::from("pub(crate) const FAMILIES: &[FamilySpec] = &[\n");

    for dir in family_dirs {
        let family = dir
            .file_name()
            .and_then(|n| n.to_str())
            .expect("UTF-8 preset family dir name")
            .to_owned();
        println!("cargo:rerun-if-changed={}", dir.display());

        let mut json_files: Vec<(String, PathBuf)> = fs::read_dir(&dir)
            .expect("read family dir")
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .map(|p| {
                let name = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .expect("UTF-8 json file name")
                    .to_owned();
                (name, p)
            })
            .collect();
        json_files.sort_by(|a, b| a.0.cmp(&b.0));

        let mut machine: Option<Value> = None;
        let mut has_quality: BTreeMap<String, bool> = BTreeMap::new();
        let mut has_material: BTreeMap<String, bool> = BTreeMap::new();

        for (name, path) in &json_files {
            println!("cargo:rerun-if-changed={}", path.display());
            let raw =
                fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            let parsed: Value = serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("invalid JSON {}: {e}", path.display()));
            if !parsed.is_object() {
                panic!("{} must be a JSON object", path.display());
            }
            if name == "machine.json" {
                machine = Some(parsed.clone());
            } else if let Some(q) = name
                .strip_prefix("process_")
                .and_then(|s| s.strip_suffix(".json"))
            {
                has_quality.insert(q.to_owned(), true);
            } else if let Some(m) = name
                .strip_prefix("filament_")
                .and_then(|s| s.strip_suffix(".json"))
            {
                has_material.insert(m.to_owned(), true);
            }

            let compact = serde_json::to_string(&parsed).expect("serialize preset JSON");
            zip.start_file(format!("{family}/{name}"), opts)
                .expect("start zip entry");
            zip.write_all(compact.as_bytes()).expect("write zip entry");
        }

        let machine =
            machine.unwrap_or_else(|| panic!("preset family {family} is missing machine.json"));
        let model = machine
            .get("printer_model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| machine.get("name").and_then(Value::as_str))
            .unwrap_or(&family);
        let (bed_origin, bed_mm) = parse_bed(&machine, &family);
        let (nozzle_mm, extruder_count) = parse_nozzle(&machine);

        let qualities: Vec<&str> = QUALITY_ORDER
            .iter()
            .filter(|(q, _)| has_quality.contains_key(*q))
            .map(|(_, variant)| *variant)
            .collect();
        if qualities.is_empty() {
            panic!("preset family {family} has no process_*.json files");
        }

        let mut materials: Vec<String> = MATERIAL_ORDER
            .iter()
            .filter(|m| has_material.contains_key(**m))
            .map(|m| (*m).to_owned())
            .collect();
        for extra in has_material.keys() {
            if !MATERIAL_ORDER.contains(&extra.as_str()) {
                materials.push(extra.clone());
            }
        }
        if materials.is_empty() {
            panic!("preset family {family} has no filament_*.json files");
        }

        let bed_type = bed_types
            .get(&family)
            .map(String::as_str)
            .unwrap_or("Textured PEI Plate");

        index.push_str("    FamilySpec {\n");
        index.push_str(&format!("        family: {:?},\n", family));
        index.push_str(&format!("        model: {:?},\n", model));
        index.push_str(&format!(
            "        bed_mm: [{:?}, {:?}, {:?}],\n",
            bed_mm[0], bed_mm[1], bed_mm[2]
        ));
        index.push_str(&format!(
            "        bed_origin: [{:?}, {:?}],\n",
            bed_origin[0], bed_origin[1]
        ));
        index.push_str(&format!("        nozzle_mm: {:?},\n", nozzle_mm));
        index.push_str(&format!("        extruder_count: {extruder_count},\n"));
        index.push_str(&format!("        bed_type: {:?},\n", bed_type));
        index.push_str("        materials: &[");
        for m in &materials {
            index.push_str(&format!("{:?}, ", m));
        }
        index.push_str("],\n");
        index.push_str("        qualities: &[");
        for q in &qualities {
            index.push_str(&format!("{q}, "));
        }
        index.push_str("],\n");
        index.push_str("    },\n");
    }

    index.push_str("];\n");
    zip.finish().expect("finish presets.zip");
    fs::write(out_dir.join("presets_index.rs"), index).expect("write presets_index.rs");
}

fn read_bed_types(manifest_path: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(text) = fs::read_to_string(manifest_path) else {
        return out;
    };
    let v: Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("invalid {}: {e}", manifest_path.display()));
    if let Some(arr) = v.get("printers").and_then(Value::as_array) {
        for p in arr {
            if let (Some(fam), Some(bt)) = (
                p.get("family").and_then(Value::as_str),
                p.get("bed_type").and_then(Value::as_str),
            ) {
                out.insert(fam.to_owned(), bt.to_owned());
            }
        }
    }
    out
}

fn parse_bed(machine: &Value, family: &str) -> ([f32; 2], [f32; 3]) {
    let area = machine
        .get("printable_area")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{family}: machine.json missing printable_area"));
    let (mut min_x, mut max_x) = (f32::INFINITY, f32::NEG_INFINITY);
    let (mut min_y, mut max_y) = (f32::INFINITY, f32::NEG_INFINITY);
    for pt in area {
        if let Some(s) = pt.as_str()
            && let Some((xs, ys)) = s.split_once('x')
            && let (Ok(x), Ok(y)) = (xs.parse::<f32>(), ys.parse::<f32>())
        {
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
    }
    if !min_x.is_finite() || !min_y.is_finite() {
        panic!("{family}: machine.json has no valid printable_area points");
    }
    let z = machine
        .get("printable_height")
        .and_then(|v| match v {
            Value::String(s) => s.parse::<f32>().ok(),
            Value::Number(n) => n.as_f64().map(|f| f as f32),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{family}: machine.json missing printable_height"));
    ([min_x, min_y], [max_x - min_x, max_y - min_y, z])
}

fn parse_nozzle(machine: &Value) -> (f32, usize) {
    match machine.get("nozzle_diameter") {
        Some(Value::Array(arr)) => {
            let count = arr.len().max(1);
            let d = arr
                .first()
                .and_then(|v| match v {
                    Value::String(s) => s.parse::<f32>().ok(),
                    Value::Number(n) => n.as_f64().map(|f| f as f32),
                    _ => None,
                })
                .unwrap_or(0.4);
            (d, count)
        }
        Some(Value::String(s)) => (s.parse::<f32>().unwrap_or(0.4), 1),
        Some(Value::Number(n)) => (n.as_f64().map_or(0.4, |f| f as f32), 1),
        _ => (0.4, 1),
    }
}
