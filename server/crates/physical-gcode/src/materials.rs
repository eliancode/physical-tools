//! What each filament needs: temperature windows, density and cooling. The windows follow the vendored
//! OrcaSlicer filament presets (`server/presets/*/filament_*.json`) with a little slack, so a file sliced with
//! those presets passes and one with the wrong filament's temperatures does not.

/// Filament diameter in mm.
pub const FILAMENT_DIAMETER_MM: f64 = 1.75;

#[derive(Clone, Copy, Debug)]
pub struct Cooling {
    /// The part-cooling fan must run.
    pub needs_fan: bool,
    /// 1-based layer from which the fan must be on (slicers keep it off for the first layers).
    pub from_layer: usize,
    /// Above this fan speed (0..=1) the part cracks and splits layers.
    pub max_fan: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Material {
    /// Canonical name.
    pub name: &'static str,
    /// Printing nozzle temperature window in °C.
    pub nozzle_c: (f64, f64),
    /// Bed temperature window in °C (either plate side).
    pub bed_c: (f64, f64),
    /// Density in g/cm³.
    pub density: f64,
    pub cooling: Cooling,
}

const OPEN: Cooling = Cooling {
    needs_fan: true,
    from_layer: 2,
    max_fan: 1.0,
};
const LIGHT: Cooling = Cooling {
    needs_fan: true,
    from_layer: 4,
    max_fan: 1.0,
};
const NONE: Cooling = Cooling {
    needs_fan: false,
    from_layer: 4,
    max_fan: 0.9,
};

pub const MATERIALS: &[Material] = &[
    Material {
        name: "PLA",
        nozzle_c: (190.0, 240.0),
        bed_c: (25.0, 70.0),
        density: 1.24,
        cooling: OPEN,
    },
    Material {
        name: "PETG",
        nozzle_c: (220.0, 270.0),
        bed_c: (55.0, 90.0),
        density: 1.27,
        cooling: LIGHT,
    },
    Material {
        name: "ABS",
        nozzle_c: (240.0, 280.0),
        bed_c: (80.0, 110.0),
        density: 1.04,
        cooling: NONE,
    },
    Material {
        name: "ASA",
        nozzle_c: (240.0, 280.0),
        bed_c: (80.0, 110.0),
        density: 1.07,
        cooling: NONE,
    },
    Material {
        name: "TPU",
        nozzle_c: (200.0, 250.0),
        bed_c: (25.0, 65.0),
        density: 1.21,
        cooling: OPEN,
    },
    Material {
        name: "PLA-CF",
        nozzle_c: (190.0, 240.0),
        bed_c: (35.0, 75.0),
        density: 1.3,
        cooling: OPEN,
    },
    Material {
        name: "PETG-CF",
        nozzle_c: (230.0, 280.0),
        bed_c: (55.0, 90.0),
        density: 1.3,
        cooling: LIGHT,
    },
    Material {
        name: "PA-CF",
        nozzle_c: (260.0, 300.0),
        bed_c: (60.0, 110.0),
        density: 1.3,
        cooling: NONE,
    },
];

/// Used for grams when the material is unknown.
pub const DEFAULT_DENSITY: f64 = 1.24;

/// The material a name stands for, case-insensitively: `pla+` is PLA, `PAHT-CF` is PA-CF, and a custom `PLA-silk`
/// prints with PLA's numbers. `None` for anything else.
pub fn lookup(name: &str) -> Option<&'static Material> {
    let n: String = name.trim().to_ascii_uppercase().replace(['_', ' '], "-");
    let n = n.trim_end_matches('+');
    let n = match n {
        "PAHT-CF" | "PA12-CF" | "PA-CF" => "PA-CF",
        "TPU-95A" => "TPU",
        other => other,
    };
    let find = |s: &str| MATERIALS.iter().find(|m| m.name == s);
    find(n).or_else(|| find(n.split('-').next().unwrap_or("")))
}
