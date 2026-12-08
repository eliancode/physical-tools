//! How the manager reads G-code. A trait so the manager does not depend on `physical_gcode::analyze` being finished,
//! and tests can script reports.

use physical_gcode::GcodeReport;
use physical_types::device::PrinterProfile;

pub trait GcodeAnalyzer: Send + Sync {
    /// Analyze `gcode` for a printer with `profile`, printing `material`.
    fn analyze(&self, gcode: &str, profile: &PrinterProfile, material: &str) -> GcodeReport;
}

/// The real analysis: [`physical_gcode::analyze`].
#[derive(Clone, Copy, Debug, Default)]
pub struct StockAnalyzer;

impl GcodeAnalyzer for StockAnalyzer {
    fn analyze(&self, gcode: &str, profile: &PrinterProfile, material: &str) -> GcodeReport {
        physical_gcode::analyze(gcode, profile, material)
    }
}

impl<F> GcodeAnalyzer for F
where
    F: Fn(&str, &PrinterProfile, &str) -> GcodeReport + Send + Sync,
{
    fn analyze(&self, gcode: &str, profile: &PrinterProfile, material: &str) -> GcodeReport {
        self(gcode, profile, material)
    }
}
