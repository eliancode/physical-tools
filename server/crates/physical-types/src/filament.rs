use crate::ids::{DeviceId, SpoolId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Spool {
    pub id: SpoolId,
    /// `PLA`, `PETG`, `ABS`, `ASA`, `TPU`, `PLA-CF`, ...
    pub material: String,
    pub color: String,
    pub brand: Option<String>,
    pub diameter_mm: f32,
    /// Filament weight when new, grams (net, without the spool).
    pub initial_g: f32,
    /// Estimated grams left. Deducted when a print finishes, from the request's weight (or the printer's report).
    pub remaining_g: f32,
    /// The printer it is loaded in, if any.
    pub loaded_in: Option<DeviceId>,
}

impl Spool {
    /// Whether `grams` more fit on this spool, with a 10 g safety margin.
    pub fn has_enough_for(&self, grams: f32) -> bool {
        self.remaining_g >= grams + 10.0
    }
}
