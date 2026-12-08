//! The printer's own OrcaSlicer presets, embedded in the binary, and what a slice request turns them into.
//!
//! The files are the stock Elegoo Centauri Carbon 2 (0.4 nozzle) presets from OrcaSlicer v2.5.2, flattened
//! (`presets/elegoo-cc2/SOURCE`). Every slice starts from them, so the start sequence, first layer and end sequence
//! are the printer's. The old harness's tuning is kept here: fine-quality walls slowed for visible parts, the
//! support gaps that released cleanly, the pressure advance the firmware keeps, and the brim keys Orca needs set.

use crate::{Quality, SliceRequest, WorkerError};
use serde_json::{Map, Value};

/// The only preset family so far.
pub const FAMILY: &str = "elegoo-cc2";
/// The plate side every slice uses: the textured PEI side (its bed temperature is `textured_plate_temp`).
const PLATE_BED_TYPE: &str = "Textured PEI Plate";
const PLATE_TEMP_KEY: &str = "textured_plate_temp";

const FILES: &[(&str, &str)] = &[
    (
        "machine.json",
        include_str!("../../../presets/elegoo-cc2/machine.json"),
    ),
    (
        "process_fine.json",
        include_str!("../../../presets/elegoo-cc2/process_fine.json"),
    ),
    (
        "process_optimal.json",
        include_str!("../../../presets/elegoo-cc2/process_optimal.json"),
    ),
    (
        "process_standard.json",
        include_str!("../../../presets/elegoo-cc2/process_standard.json"),
    ),
    (
        "process_strength.json",
        include_str!("../../../presets/elegoo-cc2/process_strength.json"),
    ),
    (
        "process_draft.json",
        include_str!("../../../presets/elegoo-cc2/process_draft.json"),
    ),
    (
        "process_extra_draft.json",
        include_str!("../../../presets/elegoo-cc2/process_extra_draft.json"),
    ),
    (
        "filament_PLA.json",
        include_str!("../../../presets/elegoo-cc2/filament_PLA.json"),
    ),
    (
        "filament_PETG.json",
        include_str!("../../../presets/elegoo-cc2/filament_PETG.json"),
    ),
    (
        "filament_ABS.json",
        include_str!("../../../presets/elegoo-cc2/filament_ABS.json"),
    ),
    (
        "filament_ASA.json",
        include_str!("../../../presets/elegoo-cc2/filament_ASA.json"),
    ),
    (
        "filament_TPU.json",
        include_str!("../../../presets/elegoo-cc2/filament_TPU.json"),
    ),
    (
        "filament_PLA-CF.json",
        include_str!("../../../presets/elegoo-cc2/filament_PLA-CF.json"),
    ),
    (
        "filament_PETG-CF.json",
        include_str!("../../../presets/elegoo-cc2/filament_PETG-CF.json"),
    ),
    (
        "filament_PA-CF.json",
        include_str!("../../../presets/elegoo-cc2/filament_PA-CF.json"),
    ),
];

/// The materials with a filament preset, as the requests name them.
pub const MATERIALS: &[&str] = &[
    "PLA", "PETG", "ABS", "ASA", "TPU", "PLA-CF", "PETG-CF", "PA-CF",
];

/// Every quality, finest first.
pub const QUALITIES: &[Quality] = &[
    Quality::Fine,
    Quality::Optimal,
    Quality::Standard,
    Quality::Strength,
    Quality::Draft,
    Quality::ExtraDraft,
];

/// Fine is for parts someone keeps: the visible walls are slowed, and supports get the gaps that released cleanly on
/// the car's helmet (the old harness's QUALITY_TUNING, 2026-11-26/27).
const FINE_TUNING: &[(&str, &str)] = &[
    ("outer_wall_speed", "60"),
    ("outer_wall_acceleration", "2000"),
    ("inner_wall_speed", "120"),
    ("top_surface_speed", "80"),
    ("support_top_z_distance", "0.24"),
    ("support_bottom_z_distance", "0.24"),
    ("support_interface_top_layers", "2"),
    ("support_object_xy_distance", "0.5"),
];
/// Brim keys the stock presets leave out. Without a brim_type Orca runs auto_brim, which ignores the width.
const BRIM_DEFAULTS: &[(&str, &str)] = &[
    ("brim_type", "auto_brim"),
    ("brim_use_efc_outline", "0"),
    ("brim_ears_max_angle", "125"),
    ("brim_ears_detection_length", "1"),
];
/// The firmware keeps its own pressure advance; the stock filament preset would override it.
const FILAMENT_TUNING: &[(&str, &str)] = &[("enable_pressure_advance", "0")];

/// The embedded text of one preset file.
pub fn file(name: &str) -> Option<&'static str> {
    FILES.iter().find(|(n, _)| *n == name).map(|(_, t)| *t)
}

/// Every embedded file name.
#[cfg(test)]
pub fn file_names() -> impl Iterator<Item = &'static str> {
    FILES.iter().map(|(n, _)| *n)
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

/// The material's canonical name (`PLA-CF`), matched case-insensitively.
pub fn material_key(material: &str) -> Result<&'static str, WorkerError> {
    MATERIALS
        .iter()
        .copied()
        .find(|m| m.eq_ignore_ascii_case(material.trim()))
        .ok_or_else(|| {
            WorkerError::Reported(format!(
                "no filament preset for {material:?} on the {FAMILY} printer; known: {}",
                MATERIALS.join(", ")
            ))
        })
}

/// The two settings files one slice uses, as Orca reads them: `process` and `filament` are complete, flat JSON
/// objects (Orca's CLI does not follow `inherits`). `machine` is the printer's own file, unchanged.
#[derive(Debug, Clone)]
pub struct SlicePlan {
    pub machine: String,
    pub process: Value,
    pub filament: Value,
}

/// Build the settings for a request: the printer's presets, then the quality tuning and supports, then the request's
/// overrides last. An override is a key of the process or the filament preset; any other key is refused, since Orca
/// would ignore it without a word.
pub fn plan(req: &SliceRequest) -> Result<SlicePlan, WorkerError> {
    if req.preset_family != FAMILY {
        return Err(WorkerError::Reported(format!(
            "no preset family {:?}; known: {FAMILY}",
            req.preset_family
        )));
    }
    let material = material_key(&req.material)?;
    let bad =
        |what: &str| WorkerError::Reported(format!("the {what} preset is missing from the build"));

    let mut filament = object(file(&format!("filament_{material}.json")), "filament")
        .ok_or_else(|| bad("filament"))?;
    for (k, v) in FILAMENT_TUNING {
        filament.insert((*k).into(), list(v));
    }
    if let Some(id) = (material == "PLA").then_some("EPLAB00") {
        filament.insert("filament_id".into(), Value::String(id.into()));
    }
    filament.insert("from".into(), Value::String("User".into()));

    let mut process =
        object(file(process_file(req.quality)), "process").ok_or_else(|| bad("process"))?;
    for (k, v) in BRIM_DEFAULTS {
        process
            .entry((*k).to_owned())
            .or_insert_with(|| Value::String((*v).into()));
    }
    if req.quality == Quality::Fine {
        for (k, v) in FINE_TUNING {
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
    process.insert("curr_bed_type".into(), Value::String(PLATE_BED_TYPE.into()));
    let name = format!(
        "physical-tools {} ({})",
        quality_name(req.quality),
        process_height(&process)
    );
    process.insert("name".into(), Value::String(name.clone()));
    process.insert("print_settings_id".into(), Value::String(name));
    process.insert("from".into(), Value::String("User".into()));

    for (k, v) in &req.overrides {
        if process.contains_key(k) {
            process.insert(k.clone(), Value::String(v.clone()));
        } else if filament.contains_key(k) {
            // Filament values are lists in Orca's files.
            filament.insert(k.clone(), list(v));
        } else {
            return Err(WorkerError::Reported(format!(
                "override {k:?} is not a setting of the {} process or {material} filament preset \
                 (Orca would ignore it without a word)",
                quality_name(req.quality)
            )));
        }
    }

    // The bed temperature of the chosen plate side must exist, or the file would heat the bed to nothing.
    let bed = filament
        .get(PLATE_TEMP_KEY)
        .and_then(first_str)
        .and_then(|t| t.parse::<f32>().ok());
    if bed.is_none_or(|t| t <= 0.0) {
        return Err(WorkerError::Reported(format!(
            "{material} has no bed temperature for the textured plate side"
        )));
    }

    Ok(SlicePlan {
        machine: file("machine.json")
            .expect("machine.json is embedded")
            .to_owned(),
        process: Value::Object(process),
        filament: Value::Object(filament),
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

fn list(v: &str) -> Value {
    Value::Array(vec![Value::String(v.into())])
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

    fn req(quality: Quality) -> SliceRequest {
        SliceRequest {
            model: physical_types::BlobRef {
                sha256: "0".repeat(64),
                size: 0,
                name: Some("part.stl".into()),
                media_type: Some("model/stl".into()),
            },
            preset_family: FAMILY.into(),
            material: "PLA".into(),
            quality,
            supports: false,
            overrides: BTreeMap::new(),
        }
    }

    #[test]
    fn every_embedded_file_is_json_and_the_presets_load() {
        for n in file_names() {
            let text = file(n).unwrap();
            if n != "machine.json" {
                object(Some(text), n).unwrap_or_else(|| panic!("{n} is not a JSON object"));
            }
        }
        for m in MATERIALS {
            plan(&SliceRequest {
                material: (*m).into(),
                ..req(Quality::Standard)
            })
            .unwrap_or_else(|e| panic!("{m}: {e}"));
        }
        for q in QUALITIES {
            plan(&req(*q)).unwrap();
        }
    }

    #[test]
    fn fine_gets_its_tuning_and_supports_their_settings() {
        let mut r = req(Quality::Fine);
        r.supports = true;
        let p = plan(&r).unwrap();
        assert_eq!(p.process["outer_wall_speed"], "60");
        assert_eq!(p.process["enable_support"], "1");
        assert_eq!(p.process["support_type"], "normal(auto)");
        assert_eq!(p.process["brim_type"], "auto_brim");
        assert_eq!(p.process["curr_bed_type"], PLATE_BED_TYPE);
        assert_eq!(p.filament["enable_pressure_advance"], list("0"));
        assert_eq!(p.filament["filament_id"], "EPLAB00");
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
        assert_eq!(p.filament["nozzle_temperature"], list("205"));
    }

    #[test]
    fn an_unknown_override_is_refused() {
        let mut r = req(Quality::Fine);
        r.overrides.insert("not_a_setting".into(), "1".into());
        let err = plan(&r).unwrap_err();
        assert!(err.to_string().contains("not_a_setting"), "{err}");
    }

    #[test]
    fn an_unknown_material_or_family_is_refused() {
        let err = plan(&SliceRequest {
            material: "Unobtainium".into(),
            ..req(Quality::Fine)
        })
        .unwrap_err();
        assert!(err.to_string().contains("known: PLA"), "{err}");
        let err = plan(&SliceRequest {
            preset_family: "prusa".into(),
            ..req(Quality::Fine)
        })
        .unwrap_err();
        assert!(err.to_string().contains("prusa"), "{err}");
    }
}
