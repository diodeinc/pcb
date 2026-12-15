//! Source-independent electrical connectivity.
//!
//! The KiCad and Zener frontends independently reduce their source models to
//! the shared graph. Analysis can then compare graphs without either frontend
//! depending on the other source format.

mod bus_name;
pub(crate) mod kicad;
mod raw;
mod zener;

pub(crate) use bus_name::bus_member_names;
pub use kicad::{
    ConnectivityItemRef, ManagedSymbolSlot, PhysicalConnectivity, PhysicalIsland, PinVisibility,
    managed_symbol_slots, points_connect,
};
pub(crate) use kicad::{
    CutGraph, CutNode, PhysicalPinRef, bus_aliases, cut_graph, reduce_with_provenance,
    reduce_with_provenance_and_pins,
};
pub(crate) use raw::TerminalIndex;
pub(crate) use zener::{
    connected_component_terminals, named_connected_nets, not_connected_terminals,
};

pub use raw::{
    ComponentIdentity, ComponentNode, ComponentOrigin, ConnectionGroup, ConnectionOrigin,
    ConnectivityGraph, IslandRef, SymbolLocation, Terminal,
};

use pcb_sch::Schematic;

use crate::SchDocument;

impl ConnectivityGraph {
    pub fn from_zener(netlist: &Schematic) -> anyhow::Result<Self> {
        zener::reduce(netlist)
    }

    pub fn from_kicad(document: &SchDocument) -> anyhow::Result<Self> {
        // Standalone analysis includes hidden pins to match KiCad's implicit
        // hidden-power-pin connectivity. Reconciliation uses visible pins only.
        Ok(reduce_with_provenance(document, PinVisibility::IncludeHidden)?.graph)
    }
}

impl PhysicalConnectivity {
    pub fn from_kicad(
        document: &SchDocument,
        pin_visibility: PinVisibility,
    ) -> anyhow::Result<Self> {
        reduce_with_provenance(document, pin_visibility)
    }
}
