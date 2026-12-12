//! The `diode.*` NonstandardAttribute vocabulary generated feature sets
//! carry: what the writers of board arrays emit and the importer reads back.

use anyhow::{Context, Result};

/// Declares the holes of a set to be breakaway perforations.
pub const ARRAY_SEPARATION_ATTRIBUTE_NAME: &str = "diode.array_separation";
pub const ARRAY_SEPARATION_MOUSE_BITE_VALUE: &str = "mouse_bite";

/// Declares a Set an area kept blank for a mark made on each panel after
/// fabrication, such as a serial number. IPC-2581 has no element for one. The
/// symbol and module attributes say what the area of a Data Matrix or a QR
/// code is sized for.
pub const MARKING_AREA_ATTRIBUTE_NAME: &str = "diode.marking_area";
pub const MARKING_AREA_SERIAL_DATA_MATRIX_VALUE: &str = "serial_data_matrix";
/// The serial number again, as human-readable text.
pub const MARKING_AREA_SERIAL_TEXT_VALUE: &str = "serial_text";
/// A QR code of the serial of the one board the area is on, where the others
/// are the panel's.
pub const MARKING_AREA_BOARD_SERIAL_QR_VALUE: &str = "board_serial_qr";
pub const MARKING_AREA_SYMBOL_ATTRIBUTE_NAME: &str = "diode.marking_area_symbol";
pub const MARKING_AREA_MODULE_ATTRIBUTE_NAME: &str = "diode.marking_area_module_mm";

pub const COPPER_BALANCE_ATTRIBUTE_NAME: &str = "diode.copper_balance";
pub const COPPER_BALANCE_LATTICE_ATTRIBUTE_NAME: &str = "diode.copper_balance_lattice";
pub const COPPER_BALANCE_LATTICE_ORIGIN_X_ATTRIBUTE_NAME: &str =
    "diode.copper_balance_lattice_origin_x_mm";
pub const COPPER_BALANCE_LATTICE_ORIGIN_Y_ATTRIBUTE_NAME: &str =
    "diode.copper_balance_lattice_origin_y_mm";
pub const COPPER_BALANCE_LATTICE_PITCH_ATTRIBUTE_NAME: &str =
    "diode.copper_balance_lattice_pitch_mm";
pub const COPPER_BALANCE_VOID_RADIUS_ATTRIBUTE_NAME: &str = "diode.copper_balance_void_radius_mm";
pub const COPPER_BALANCE_VOID_CORNER_RADIUS_ATTRIBUTE_NAME: &str =
    "diode.copper_balance_void_corner_radius_mm";
pub const COPPER_BALANCE_LATTICE_VALUE: &str = "staggered-hex-v1";

/// The role a generated copper-balance feature set declares through
/// [`COPPER_BALANCE_ATTRIBUTE_NAME`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopperBalanceKind {
    Plane,
    Web,
    FullVoid,
    /// A boundary void emitted as an explicit clipped contour rather than a
    /// lattice hex instance.
    EdgeVoid,
    BoundaryWeb,
}

impl CopperBalanceKind {
    const ALL: [Self; 5] = [
        Self::Plane,
        Self::Web,
        Self::FullVoid,
        Self::EdgeVoid,
        Self::BoundaryWeb,
    ];

    pub fn attribute_value(self) -> &'static str {
        match self {
            Self::Plane => "plane",
            Self::Web => "web",
            Self::FullVoid => "full_void",
            Self::EdgeVoid => "edge_void",
            Self::BoundaryWeb => "boundary_web",
        }
    }

    pub(crate) fn from_attribute_value(value: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.attribute_value() == value)
            .with_context(|| format!("unknown diode.copper_balance value '{value}'"))
    }
}
