//! Embedded OrcaSlicer presets for supported printers, and what a slice request turns them into.
//!
//! Each family under `server/presets/<family>/` holds stock 0.4 mm nozzle presets flattened from
//! SoftFever/OrcaSlicer v2.5.2 (`server/presets/SOURCE`), packed into a compressed archive at build time
//! (`build.rs`) so the server ships as one self-contained binary. Every slice starts from the printer's own
//! presets, so the start sequence, first layer and end sequence belong to that machine. For `elegoo-cc2`,
//! the tested hardware tuning is preserved on top (slowed fine-quality walls, support release gaps, firmware
//! pressure advance and PLA filament id).

use crate::{PresetFamily, Quality, SliceRequest, WorkerError};
use serde_json::{Map, Value};
use std::io::{Cursor, Read};

/// The Elegoo Centauri Carbon 2 family, which carries hardware-tested tuning on top of its stock presets.
pub const ELEGOO_CC2: &str = "elegoo-cc2";

/// Metadata for one embedded printer preset family, generated from `server/presets/` by `build.rs`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FamilySpec {
    pub family: &'static str,
    pub model: &'static str,
    pub bed_mm: [f32; 3],
    pub bed_origin: [f32; 2],
    pub nozzle_mm: f32,
    pub extruder_count: usize,
    pub bed_type: &'static str,
    pub materials: &'static [&'static str],
    pub qualities: &'static [Quality],
}

include!(concat!(env!("OUT_DIR"), "/presets_index.rs"));

const ARCHIVE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/presets.zip"));

/// Fine is for parts someone keeps: the visible walls are slowed, and supports get the gaps that released cleanly on
/// the car's helmet (the old harness's QUALITY_TUNING, 2026-11-26/27). Applied to `elegoo-cc2`.
const CC2_FINE_TUNING: &[(&str, &str)] = &[
    ("outer_wall_speed", "60"),
    ("outer_wall_acceleration", "2000"),
    ("inner_wall_speed", "120"),
    ("top_surface_speed", "80"),
    ("support_top_z_distance", "0.24"),
    ("support_bottom_z_distance", "0.24"),
    ("support_interface_top_layers", "2"),
    ("support_object_xy_distance", "0.5"),
];
/// Brim keys some stock presets leave out. Without a brim_type Orca runs auto_brim, which ignores the width.
const BRIM_DEFAULTS: &[(&str, &str)] = &[
    ("brim_type", "auto_brim"),
    ("brim_use_efc_outline", "0"),
    ("brim_ears_max_angle", "125"),
    ("brim_ears_detection_length", "1"),
];
/// The CC2 firmware keeps its own pressure advance; the stock filament preset would override it.
const CC2_FILAMENT_TUNING: &[(&str, &str)] = &[("enable_pressure_advance", "0")];

/// All embedded preset families, in sorted family-id order.
pub fn families() -> Vec<PresetFamily> {
    FAMILIES
        .iter()
        .map(|s| PresetFamily {
            family: s.family.to_owned(),
            model: Some(s.model.to_owned()),
            bed_mm: Some(s.bed_mm),
            bed_origin: Some(s.bed_origin),
            nozzle_mm: Some(s.nozzle_mm),
            materials: s.materials.iter().map(|m| (*m).to_owned()).collect(),
            qualities: s.qualities.to_vec(),
        })
        .collect()
}

pub(crate) fn spec(family: &str) -> Option<&'static FamilySpec> {
    let wanted = family.trim();
    FAMILIES
        .iter()
        .find(|s| s.family.eq_ignore_ascii_case(wanted))
}

/// The embedded text of one preset file within `family`.
pub fn file(family: &str, name: &str) -> Option<String> {
    let mut zip = zip::ZipArchive::new(Cursor::new(ARCHIVE)).ok()?;
    let mut entry = zip.by_name(&format!("{family}/{name}")).ok()?;
    let mut text = String::new();
    entry.read_to_string(&mut text).ok()?;
    Some(text)
}

pub fn quality_name(q: Quality) -> &'static str {
    match q {
        Quality::Fine => "fine",
        Quality::Optimal => "optimal",
        Quality::Standard => "standard",
        Quality::Strength => "strength",
        Quality::Draft => "draft",
        Quality::ExtraDraft => "extra_draft",
    }
}

fn process_file(q: Quality) -> &'static str {
    match q {
        Quality::Fine => "process_fine.json",
        Quality::Optimal => "process_optimal.json",
        Quality::Standard => "process_standard.json",
        Quality::Strength => "process_strength.json",
        Quality::Draft => "process_draft.json",
        Quality::ExtraDraft => "process_extra_draft.json",
    }
}

/// The filament temperature key Orca reads for a given `curr_bed_type`.
fn plate_temp_key(bed_type: &str) -> &'static str {
    match bed_type {
        "High Temp Plate" | "Smooth PEI Plate" => "hot_plate_temp",
        "Cool Plate" => "cool_plate_temp",
        "Engineering Plate" => "eng_plate_temp",
        "Supertack Plate" => "supertack_plate_temp",
        _ => "textured_plate_temp",
    }
}

/// The material's canonical name (`PLA-CF`), matched case-insensitively against `spec`.
fn material_key(spec: &FamilySpec, material: &str) -> Result<&'static str, WorkerError> {
    spec.materials
        .iter()
        .copied()
        .find(|m| m.eq_ignore_ascii_case(material.trim()))
        .ok_or_else(|| {
            WorkerError::Reported(format!(
                "no filament preset for {material:?} on the {} printer; known: {}",
                spec.family,
                spec.materials.join(", ")
            ))
        })
}

/// The settings files one slice uses, as Orca reads them: `process` and `filament` are complete, flat JSON
/// objects (Orca's CLI does not follow `inherits`). `machine` is the printer's own file, unchanged.
#[derive(Debug, Clone)]
pub struct SlicePlan {
    pub machine: String,
    pub process: Value,
    pub filament: Value,
    pub extruder_count: usize,
}

/// Build the settings for a request: the printer's presets, then any printer-specific tuning and supports, then the
/// request's overrides last. An override is a key of the process or the filament preset; any other key is refused,
/// since Orca would ignore it without a word.
pub fn plan(req: &SliceRequest) -> Result<SlicePlan, WorkerError> {
    let spec = spec(&req.preset_family).ok_or_else(|| {
        let known: Vec<&str> = FAMILIES.iter().map(|s| s.family).collect();
        WorkerError::Reported(format!(
            "no preset family {:?}; known: {}",
            req.preset_family,
            known.join(", ")
        ))
    })?;
    let material = material_key(spec, &req.material)?;
    if !spec.qualities.contains(&req.quality) {
        let known: Vec<&str> = spec.qualities.iter().map(|q| quality_name(*q)).collect();
        return Err(WorkerError::Reported(format!(
            "no {:?} quality preset on the {} printer; known: {}",
            quality_name(req.quality),
            spec.family,
            known.join(", ")
        )));
    }
    let bad =
        |what: &str| WorkerError::Reported(format!("the {what} preset is missing from the build"));
    let is_cc2 = spec.family == ELEGOO_CC2;

    let mut filament = object(
        file(spec.family, &format!("filament_{material}.json")).as_deref(),
        "filament",
    )
    .ok_or_else(|| bad("filament"))?;
    if is_cc2 {
        for (k, v) in CC2_FILAMENT_TUNING {
            filament.insert((*k).into(), list(v, 1));
        }
        if let Some(id) = (material == "PLA").then_some("EPLAB00") {
            filament.insert("filament_id".into(), Value::String(id.into()));
        }
    }
    filament.insert("from".into(), Value::String("User".into()));

    let mut process = object(
        file(spec.family, process_file(req.quality)).as_deref(),
        "process",
    )
    .ok_or_else(|| bad("process"))?;
    for (k, v) in BRIM_DEFAULTS {
        process
            .entry((*k).to_owned())
            .or_insert_with(|| Value::String((*v).into()));
    }
    if is_cc2 && req.quality == Quality::Fine {
        for (k, v) in CC2_FINE_TUNING {
            process.insert((*k).into(), Value::String((*v).into()));
        }
    }
    process.insert(
        "enable_support".into(),
        Value::String(if req.supports { "1" } else { "0" }.into()),
    );
    if req.supports {
        process.insert("support_type".into(), Value::String("normal(auto)".into()));
    }
    process.insert("curr_bed_type".into(), Value::String(spec.bed_type.into()));
    let name = format!(
        "physical-tools {} ({})",
        quality_name(req.quality),
        process_height(&process)
    );
    process.insert("name".into(), Value::String(name.clone()));
    process.insert("print_settings_id".into(), Value::String(name));
    process.insert("from".into(), Value::String("User".into()));

    for (k, v) in &req.overrides {
        if let Some(existing) = process.get(k) {
            let new_val = match existing {
                Value::Array(a) if !a.is_empty() => list(v, a.len()),
                _ => Value::String(v.clone()),
            };
            process.insert(k.clone(), new_val);
        } else if let Some(existing) = filament.get(k) {
            // Preserve the filament key's shape: most Orca filament values are lists (length 1, or one entry per
            // nozzle variant on multi-variant printers), while some keys like `filament_id` are plain strings.
            let new_val = match existing {
                Value::Array(a) => list(v, a.len().max(1)),
                _ => Value::String(v.clone()),
            };
            filament.insert(k.clone(), new_val);
        } else {
            return Err(WorkerError::Reported(format!(
                "override {k:?} is not a setting of the {} process or {material} filament preset \
                 (Orca would ignore it without a word)",
                quality_name(req.quality)
            )));
        }
    }

    // The bed temperature of the chosen plate side must exist, or the file would heat the bed to nothing.
    let active_bed_type = process
        .get("curr_bed_type")
        .and_then(first_str)
        .unwrap_or(spec.bed_type);
    let temp_key = plate_temp_key(active_bed_type);
    let bed = filament
        .get(temp_key)
        .and_then(first_str)
        .and_then(|t| t.parse::<f32>().ok());
    if bed.is_none_or(|t| t <= 0.0) {
        return Err(WorkerError::Reported(format!(
            "{material} has no bed temperature for {active_bed_type} ({temp_key})"
        )));
    }

    Ok(SlicePlan {
        machine: file(spec.family, "machine.json").expect("machine.json is embedded"),
        process: Value::Object(process),
        filament: Value::Object(filament),
        extruder_count: spec.extruder_count,
    })
}

/// The layer height in mm as the preset writes it, for the printed name.
fn process_height(process: &Map<String, Value>) -> String {
    process
        .get("layer_height")
        .and_then(first_str)
        .map_or_else(|| "? mm".into(), |h| format!("{h} mm"))
}

fn object(text: Option<&str>, what: &str) -> Option<Map<String, Value>> {
    let v: Value = serde_json::from_str(text?)
        .map_err(|e| eprintln!("embedded {what} preset is not JSON: {e}"))
        .ok()?;
    match v {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

fn list(v: &str, len: usize) -> Value {
    Value::Array(vec![Value::String(v.into()); len])
}

/// The first element of a list value, or the string itself.
fn first_str(v: &Value) -> Option<&str> {
    match v {
        Value::String(s) => Some(s),
        Value::Array(a) => a.first().and_then(Value::as_str),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn req_for(family: &str, material: &str, quality: Quality) -> SliceRequest {
        SliceRequest {
            model: physical_types::BlobRef {
                sha256: "0".repeat(64),
                size: 0,
                name: Some("part.stl".into()),
                media_type: Some("model/stl".into()),
            },
            preset_family: family.into(),
            material: material.into(),
            quality,
            supports: false,
            overrides: BTreeMap::new(),
        }
    }

    fn req(quality: Quality) -> SliceRequest {
        req_for(ELEGOO_CC2, "PLA", quality)
    }

    #[test]
    fn every_embedded_family_material_and_quality_loads() {
        assert_eq!(FAMILIES.len(), 50);
        for spec in FAMILIES {
            let machine = file(spec.family, "machine.json").unwrap();
            object(Some(&machine), "machine")
                .unwrap_or_else(|| panic!("{}/machine.json is not a JSON object", spec.family));
            assert!(spec.bed_mm.iter().all(|&d| d > 0.0), "{}", spec.family);
            assert!(spec.nozzle_mm > 0.0, "{}", spec.family);
            for m in spec.materials {
                for q in spec.qualities {
                    plan(&req_for(spec.family, m, *q))
                        .unwrap_or_else(|e| panic!("{}/{m}/{q:?}: {e}", spec.family));
                }
            }
        }
    }

    #[test]
    fn fine_gets_cc2_tuning_and_supports_their_settings() {
        let mut r = req(Quality::Fine);
        r.supports = true;
        let p = plan(&r).unwrap();
        assert_eq!(p.process["outer_wall_speed"], "60");
        assert_eq!(p.process["enable_support"], "1");
        assert_eq!(p.process["support_type"], "normal(auto)");
        assert_eq!(p.process["brim_type"], "auto_brim");
        assert_eq!(p.process["curr_bed_type"], "Textured PEI Plate");
        assert_eq!(p.filament["enable_pressure_advance"], list("0", 1));
        assert_eq!(p.filament["filament_id"], "EPLAB00");
    }

    #[test]
    fn non_cc2_printers_keep_their_own_tuning_and_bed_type() {
        let bambu = plan(&req_for("bambu-x1c", "PLA", Quality::Fine)).unwrap();
        assert_eq!(bambu.process["curr_bed_type"], "Textured PEI Plate");
        assert_ne!(
            bambu.filament.get("filament_id"),
            Some(&Value::String("EPLAB00".into()))
        );
        assert_eq!(bambu.extruder_count, 1);

        let prusa = plan(&req_for("prusa-core-one", "PLA", Quality::Standard)).unwrap();
        assert_eq!(prusa.process["curr_bed_type"], "High Temp Plate");

        let h2d = plan(&req_for("bambu-h2d", "PLA", Quality::Standard)).unwrap();
        assert_eq!(h2d.extruder_count, 2);
    }

    #[test]
    fn a_standard_slice_keeps_the_preset_walls() {
        let p = plan(&req(Quality::Standard)).unwrap();
        assert_eq!(p.process["outer_wall_speed"], "160");
        assert_eq!(p.process["layer_height"], "0.2");
    }

    #[test]
    fn overrides_win_over_quality_and_support_tuning() {
        let mut r = req(Quality::Fine);
        r.supports = true;
        r.overrides.insert("outer_wall_speed".into(), "150".into());
        r.overrides
            .insert("support_type".into(), "tree(auto)".into());
        r.overrides
            .insert("nozzle_temperature".into(), "205".into());
        let p = plan(&r).unwrap();
        assert_eq!(p.process["outer_wall_speed"], "150");
        assert_eq!(p.process["support_type"], "tree(auto)");
        assert_eq!(p.filament["nozzle_temperature"], list("205", 1));
    }

    #[test]
    fn multi_variant_filament_overrides_preserve_list_length() {
        let mut r = req_for("bambu-p2s", "PLA", Quality::Standard);
        r.overrides
            .insert("nozzle_temperature".into(), "215".into());
        let p = plan(&r).unwrap();
        assert_eq!(p.filament["nozzle_temperature"], list("215", 3));
    }

    #[test]
    fn an_unknown_override_is_refused() {
        let mut r = req(Quality::Fine);
        r.overrides.insert("not_a_setting".into(), "1".into());
        let err = plan(&r).unwrap_err();
        assert!(err.to_string().contains("not_a_setting"), "{err}");
    }

    #[test]
    fn an_unknown_material_quality_or_family_is_refused() {
        let err = plan(&SliceRequest {
            material: "Unobtainium".into(),
            ..req(Quality::Fine)
        })
        .unwrap_err();
        assert!(err.to_string().contains("known: PLA"), "{err}");
        let err = plan(&SliceRequest {
            preset_family: "no-such-printer".into(),
            ..req(Quality::Fine)
        })
        .unwrap_err();
        assert!(err.to_string().contains("no-such-printer"), "{err}");
        let err = plan(&req_for("sovol-sv08", "PLA", Quality::Fine)).unwrap_err();
        assert!(err.to_string().contains("fine"), "{err}");
    }
}
