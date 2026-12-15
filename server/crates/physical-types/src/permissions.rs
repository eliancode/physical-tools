//! Capabilities and permission modes. The server's config picks a mode (plus optional extra capabilities); the
//! server enforces it at the tool call. A call whose capability is not granted is refused, and the agent is told
//! which mode would allow it.
//!
//! Starting a real print and looking through a camera are the two capabilities no mode grants: they exist only as
//! `StartPrint` and `Camera` in the config's `extra` list, and T3 Code asks the person to approve every call that
//! uses them (`notes/print-autonomy.md`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Read files in the project folders the server may use.
    ReadWorkspace,
    /// Write files in the project folders the server may use.
    WriteWorkspace,
    /// Build CAD geometry through a worker.
    RunCad,
    /// Slice a model into G-code.
    Slice,
    /// Run simulations through a worker.
    Simulate,
    /// Read printer status, queue and filament.
    ReadDevices,
    /// File a print request, and approve, reorder, withdraw or decline requests. Never starts a print.
    RequestPrint,
    /// Add, load and remove filament spools.
    ManageFilament,
    /// Start or cancel a real print on a real printer. No mode grants it; only `extra = ["start_print"]` does, and
    /// T3 Code asks the person to approve each such call.
    StartPrint,
    /// Take a still image with a printer's camera. No mode grants it; only `extra = ["camera"]` does, and T3 Code
    /// asks the person to approve each such call (a camera sees the person's room).
    Camera,
    /// Report and read complaints and feature requests about physical-tools. Every mode grants it.
    Feedback,
    /// Record and read observations of the physical world, shared by every thread on this machine. Every mode
    /// grants it.
    Memory,
}

/// A named bundle of auto-permissions the person picks from. The person may also tick capabilities one by one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Read-only apart from feedback and the memory of the physical world; design, filament and print requests are refused.
    Ask,
    /// Design freely (workspace, CAD, slicing, simulation) and manage filament; print requests are refused.
    Design,
    /// Like `Design`, and may file and manage print requests. Starting a print is never part of a mode.
    Plan,
}

impl PermissionMode {
    pub fn capabilities(self) -> BTreeSet<Capability> {
        use Capability::*;
        let mut s: BTreeSet<_> = [ReadWorkspace, ReadDevices, Feedback, Memory].into();
        if matches!(self, PermissionMode::Design | PermissionMode::Plan) {
            s.extend([WriteWorkspace, RunCad, Slice, Simulate, ManageFilament]);
        }
        if matches!(self, PermissionMode::Plan) {
            s.insert(RequestPrint);
        }
        s
    }
}

#[allow(clippy::derivable_impls)] // kept explicit: the safe default is a decision, not an accident
impl Default for PermissionMode {
    fn default() -> Self {
        PermissionMode::Ask
    }
}

/// The permissions the server grants, from its config.
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct AutoPermissions {
    pub mode: PermissionMode,
    /// Extra capabilities granted on top of the mode.
    #[serde(default)]
    pub extra: BTreeSet<Capability>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    /// Not granted: the call is refused.
    Ask,
}

impl AutoPermissions {
    pub fn granted(&self) -> BTreeSet<Capability> {
        let mut s = self.mode.capabilities();
        s.extend(self.extra.iter().copied());
        s
    }
    pub fn decide(&self, cap: Capability) -> Decision {
        if self.granted().contains(&cap) {
            Decision::Allow
        } else {
            Decision::Ask
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn modes_are_nested_and_default_asks() {
        let ask = PermissionMode::Ask.capabilities();
        let design = PermissionMode::Design.capabilities();
        let plan = PermissionMode::Plan.capabilities();
        assert!(ask.is_subset(&design) && design.is_subset(&plan));
        assert_eq!(
            AutoPermissions::default().decide(Capability::Slice),
            Decision::Ask
        );
        assert_eq!(
            AutoPermissions::default().decide(Capability::ReadDevices),
            Decision::Allow
        );
        assert_eq!(
            AutoPermissions {
                mode: PermissionMode::Design,
                ..Default::default()
            }
            .decide(Capability::RequestPrint),
            Decision::Ask
        );
        assert_eq!(
            AutoPermissions {
                mode: PermissionMode::Plan,
                ..Default::default()
            }
            .decide(Capability::RequestPrint),
            Decision::Allow
        );
    }
    #[test]
    fn start_print_is_granted_by_no_mode() {
        for mode in [
            PermissionMode::Ask,
            PermissionMode::Design,
            PermissionMode::Plan,
        ] {
            assert!(
                !mode.capabilities().contains(&Capability::StartPrint),
                "{mode:?}"
            );
        }
        assert_eq!(
            AutoPermissions {
                mode: PermissionMode::Plan,
                ..Default::default()
            }
            .decide(Capability::StartPrint),
            Decision::Ask
        );
    }
    #[test]
    fn the_camera_is_granted_by_no_mode() {
        for mode in [
            PermissionMode::Ask,
            PermissionMode::Design,
            PermissionMode::Plan,
        ] {
            assert!(
                !mode.capabilities().contains(&Capability::Camera),
                "{mode:?}"
            );
        }
        assert_eq!(
            AutoPermissions {
                mode: PermissionMode::Plan,
                ..Default::default()
            }
            .decide(Capability::Camera),
            Decision::Ask
        );
        assert_eq!(
            AutoPermissions {
                mode: PermissionMode::Ask,
                extra: [Capability::Camera].into(),
            }
            .decide(Capability::Camera),
            Decision::Allow
        );
    }
    #[test]
    fn filament_is_managed_in_design_and_plan_only() {
        assert!(
            !PermissionMode::Ask
                .capabilities()
                .contains(&Capability::ManageFilament)
        );
        assert!(
            PermissionMode::Design
                .capabilities()
                .contains(&Capability::ManageFilament)
        );
        assert!(
            PermissionMode::Plan
                .capabilities()
                .contains(&Capability::ManageFilament)
        );
    }
    #[test]
    fn extras_add_to_the_mode() {
        let p = AutoPermissions {
            mode: PermissionMode::Ask,
            extra: [Capability::Slice].into(),
        };
        assert_eq!(p.decide(Capability::Slice), Decision::Allow);
    }
}
