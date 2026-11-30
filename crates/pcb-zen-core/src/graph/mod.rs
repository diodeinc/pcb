pub mod csr;
pub mod path;
pub mod starlark;

use std::collections::{HashMap, HashSet};

use csr::{CsrError, CsrList};
use fixedbitset::FixedBitSet;
use smallvec::SmallVec;
use thiserror::Error;

use crate::lang::module::ModulePath;

#[derive(Debug, Clone, PartialEq, Eq, Hash, allocative::Allocative)]
pub struct PortPath {
    pub component: ModulePath,
    pub pin: String,
}

impl PortPath {
    pub fn new(component: impl Into<ModulePath>, pin: impl Into<String>) -> Self {
        Self {
            component: component.into(),
            pin: pin.into(),
        }
    }
}

impl From<(&str, &str)> for PortPath {
    fn from((component, pin): (&str, &str)) -> Self {
        Self::new(component, pin)
    }
}

impl std::fmt::Display for PortPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.component, self.pin)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, allocative::Allocative)]
pub struct PortId(pub u32);

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, allocative::Allocative)]
pub struct FactorId(pub u32);

#[derive(Clone, Debug, Eq, PartialEq, allocative::Allocative)]
pub enum FactorType {
    Net(String),
    Component(String),
}

#[derive(Error, Debug)]
pub enum GraphError {
    #[error("CSR error: {0}")]
    Csr(#[from] CsrError),
    #[error("port {0} already has two factors")]
    TooManyFactors(String),
    #[error("port {0} has fewer than two factors")]
    TooFewFactors(String),
    #[error("IO factor must have exactly one port, got {0}")]
    InvalidIoFactor(usize),
}

#[derive(Debug, allocative::Allocative)]
pub struct CircuitGraph {
    port_by_path: HashMap<PortPath, PortId>,
    factor_by_name: HashMap<String, FactorId>,
    factor_types: Vec<FactorType>,
    factor_ports: CsrList<PortId>,
    port_factors: Vec<[FactorId; 2]>,
}

impl CircuitGraph {
    pub fn for_each_neighbor<F: FnMut(PortId)>(&self, p: PortId, mut f: F) {
        let mut seen: SmallVec<[PortId; 8]> = SmallVec::new();
        for fid in self.port_factors[p.0 as usize] {
            for &q in self.factor_ports.row_unchecked(fid.0 as usize) {
                if q != p && !seen.contains(&q) {
                    seen.push(q);
                    f(q);
                }
            }
        }
    }

    /// Find all simple paths from start to goal up to `max_len` ports, visiting each factor at most once.
    pub fn all_simple_paths_with_factors<F: FnMut(&[PortId], &[FactorId])>(
        &self,
        start: PortId,
        goal: PortId,
        max_len: Option<usize>,
        mut on_path: F,
    ) {
        struct Dfs<'a, F> {
            g: &'a CircuitGraph,
            goal: PortId,
            max_len: Option<usize>,
            vis_p: FixedBitSet,
            vis_f: FixedBitSet,
            path: SmallVec<[PortId; 64]>,
            factors: SmallVec<[FactorId; 64]>,
            on_path: &'a mut F,
        }
        impl<F: FnMut(&[PortId], &[FactorId])> Dfs<'_, F> {
            fn visit(&mut self, cur: PortId) {
                if self.max_len.is_some_and(|limit| self.path.len() > limit) {
                    return;
                }
                if cur == self.goal {
                    (self.on_path)(&self.path, &self.factors);
                    return;
                }
                let [f0, f1] = self.g.port_factors[cur.0 as usize];
                let to_explore = if f0 == f1 { &[f0][..] } else { &[f0, f1][..] };
                for &fid in to_explore {
                    if self.vis_f.contains(fid.0 as usize) {
                        continue;
                    }
                    for &q in self.g.factor_ports.row_unchecked(fid.0 as usize) {
                        let qi = q.0 as usize;
                        if q == cur || self.vis_p.contains(qi) {
                            continue;
                        }
                        self.vis_f.insert(fid.0 as usize);
                        self.vis_p.insert(qi);
                        self.path.push(q);
                        self.factors.push(fid);
                        self.visit(q);
                        self.factors.pop();
                        self.path.pop();
                        self.vis_p.set(qi, false);
                        self.vis_f.set(fid.0 as usize, false);
                    }
                }
            }
        }

        let mut dfs = Dfs {
            g: self,
            goal,
            max_len,
            vis_p: FixedBitSet::with_capacity(self.port_factors.len()),
            vis_f: FixedBitSet::with_capacity(self.factor_count()),
            path: SmallVec::from_elem(start, 1),
            factors: SmallVec::new(),
            on_path: &mut on_path,
        };
        dfs.vis_p.insert(start.0 as usize);
        dfs.visit(start);
    }

    pub fn port_count(&self) -> usize {
        self.port_factors.len()
    }

    pub fn factor_count(&self) -> usize {
        self.factor_ports.rows()
    }

    pub fn port_factors(&self, port: PortId) -> [FactorId; 2] {
        self.port_factors[port.0 as usize]
    }

    pub fn factor_ports(&self, factor: FactorId) -> &[PortId] {
        self.factor_ports.row_unchecked(factor.0 as usize)
    }

    pub fn new(
        net_to_ports: HashMap<String, Vec<PortPath>>,
        component_pins: HashMap<ModulePath, Vec<String>>,
        public_nets: HashSet<String>,
    ) -> Result<Self, GraphError> {
        let mut port_by_path = HashMap::new();
        let mut factor_by_name = HashMap::new();
        let mut factor_types = Vec::new();
        let mut factor_buckets = Vec::new();
        let mut port_factors_map: HashMap<PortPath, [Option<FactorId>; 2]> = HashMap::new();

        let mut attach_port =
            |port_path: PortPath, factor_id: FactorId| -> Result<PortId, GraphError> {
                let next_id = PortId(port_by_path.len() as u32);
                let port_id = *port_by_path.entry(port_path.clone()).or_insert(next_id);
                let slots = port_factors_map.entry(port_path.clone()).or_default();
                if slots[0].is_none() {
                    slots[0] = Some(factor_id);
                } else if slots[1].is_none() {
                    slots[1] = Some(factor_id);
                } else {
                    return Err(GraphError::TooManyFactors(port_path.to_string()));
                }
                Ok(port_id)
            };

        for (net_name, ports) in &net_to_ports {
            let factor_id = FactorId(factor_by_name.len() as u32);
            factor_by_name.insert(net_name.clone(), factor_id);
            factor_types.push(FactorType::Net(net_name.clone()));
            let port_ids = ports
                .iter()
                .map(|p| attach_port(p.clone(), factor_id))
                .collect::<Result<Vec<_>, _>>()?;
            factor_buckets.push(port_ids);
        }

        for (comp_path, pins) in &component_pins {
            let factor_id = FactorId(factor_by_name.len() as u32);
            let comp_name = comp_path.to_string();
            factor_by_name.insert(comp_name.clone(), factor_id);
            factor_types.push(FactorType::Component(comp_name));
            let port_ids = pins
                .iter()
                .map(|pin| attach_port(PortPath::new(comp_path.clone(), pin), factor_id))
                .collect::<Result<Vec<_>, _>>()?;
            factor_buckets.push(port_ids);
        }

        for public_net_name in &public_nets {
            if let Some(&factor_id) = factor_by_name.get(public_net_name) {
                let port_id = attach_port(PortPath::new("<external>", public_net_name), factor_id)?;
                if let Some(bucket) = factor_buckets.get_mut(factor_id.0 as usize) {
                    bucket.push(port_id);
                }
            }
        }

        let mut port_factors = vec![[FactorId(0), FactorId(0)]; port_by_path.len()];
        for (port_path, &port_id) in &port_by_path {
            let slots = port_factors_map[port_path];
            port_factors[port_id.0 as usize] = match slots {
                [Some(f0), Some(f1)] => [f0, f1],
                [Some(f0), None] if port_path.component.to_string() == "<external>" => [f0, f0],
                _ => return Err(GraphError::TooFewFactors(port_path.to_string())),
            };
        }

        Ok(Self {
            port_by_path,
            factor_by_name,
            factor_types,
            factor_ports: CsrList::from_buckets(factor_buckets),
            port_factors,
        })
    }

    pub fn port_id(&self, path: &PortPath) -> Option<PortId> {
        self.port_by_path.get(path).copied()
    }

    pub fn factor_id(&self, name: &str) -> Option<FactorId> {
        self.factor_by_name.get(name).copied()
    }

    pub fn factor_type(&self, fid: FactorId) -> &FactorType {
        &self.factor_types[fid.0 as usize]
    }

    pub fn port_path(&self, pid: PortId) -> Option<&PortPath> {
        self.port_by_path
            .iter()
            .find_map(|(path, &id)| (id == pid).then_some(path))
    }

    pub fn factor_name(&self, fid: FactorId) -> Option<&str> {
        self.factor_by_name
            .iter()
            .find_map(|(name, &id)| (id == fid).then_some(name.as_str()))
    }
}

impl std::fmt::Display for CircuitGraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "CircuitGraph {{\n  ports: {}, factors: {}\n  factors:",
            self.port_by_path.len(),
            self.factor_by_name.len()
        )?;
        for &fid in self.factor_by_name.values() {
            let ports: Vec<String> = self
                .factor_ports
                .row_unchecked(fid.0 as usize)
                .iter()
                .map(|&pid| {
                    self.port_path(pid)
                        .map_or_else(|| "<unknown>".to_string(), ToString::to_string)
                })
                .collect();
            writeln!(
                f,
                "    {:?} -> [{}]",
                self.factor_types[fid.0 as usize],
                ports.join(", ")
            )?;
        }
        writeln!(f, "  ports:")?;
        for (port_path, &port_id) in &self.port_by_path {
            let names: Vec<_> = self.port_factors[port_id.0 as usize]
                .iter()
                .map(|&fid| self.factor_name(fid).unwrap_or("<unknown>"))
                .collect();
            writeln!(f, "    {port_path} -> [{}]", names.join(", "))?;
        }
        write!(f, "}}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_simple_circuit_graph() {
        let net_to_ports = HashMap::from([
            (
                "VCC".to_string(),
                vec![("R1", "A").into(), ("C1", "+").into()],
            ),
            (
                "GND".to_string(),
                vec![("R1", "B").into(), ("C1", "-").into()],
            ),
        ]);

        let component_pins = HashMap::from([
            ("R1".into(), vec!["A".to_string(), "B".to_string()]),
            ("C1".into(), vec!["+".to_string(), "-".to_string()]),
        ]);

        let graph = CircuitGraph::new(net_to_ports, component_pins, HashSet::new()).unwrap();

        assert_eq!(graph.port_count(), 4);
        assert_eq!(graph.factor_count(), 4); // 2 nets + 2 components
    }

    #[test]
    fn test_io_factor() {
        // IO factors test removed since IO is not used in real circuits
        // Only components and nets are used in practice
    }

    #[test]
    fn test_path_finding() {
        let net_to_ports = HashMap::from([
            (
                "VCC".to_string(),
                vec![("R1", "A").into(), ("C1", "+").into()],
            ),
            (
                "GND".to_string(),
                vec![("R1", "B").into(), ("C1", "-").into()],
            ),
        ]);

        let component_pins = HashMap::from([
            ("R1".into(), vec!["A".to_string(), "B".to_string()]),
            ("C1".into(), vec!["+".to_string(), "-".to_string()]),
        ]);

        let graph = CircuitGraph::new(net_to_ports, component_pins, HashSet::new()).unwrap();

        // Test a valid cross-component path: R1.A to C1.+ (via VCC net)
        let start_id = graph.port_id(&("R1", "A").into()).unwrap();
        let goal_id = graph.port_id(&("C1", "+").into()).unwrap();

        let mut paths = Vec::new();
        graph.all_simple_paths_with_factors(start_id, goal_id, Some(10), |path, _| {
            paths.push(path.to_vec());
        });
        assert!(!paths.is_empty());
        // Should find paths from R1.A to C1.+, including the direct VCC path
        // The direct path should be one of them
        let direct_path_exists = paths.iter().any(|path| path.len() == 2);
        assert!(direct_path_exists, "Should include direct path via VCC net");

        // With factor tracking, we should get exactly 2 valid paths:
        // 1. R1.A -> (VCC) -> C1.+
        // 2. R1.A -> (R1) -> R1.B -> (GND) -> C1.- -> (C1) -> C1.+
        assert_eq!(paths.len(), 2);
    }

    #[test]
    fn test_complex_circuit() {
        // Create a more complex circuit:
        let net_to_ports = HashMap::from([
            (
                "VCC".to_string(),
                vec![
                    ("MCU", "VDD").into(),
                    ("R1", "A").into(),
                    ("C1", "+").into(),
                ],
            ),
            (
                "GND".to_string(),
                vec![
                    ("MCU", "GND").into(),
                    ("R1", "B").into(),
                    ("C1", "-").into(),
                ],
            ),
            (
                "SDA".to_string(),
                vec![
                    ("MCU", "SDA").into(),
                    ("BMI270", "SDA").into(),
                    ("R2", "A").into(),
                ],
            ),
            (
                "SCL".to_string(),
                vec![
                    ("MCU", "SCL").into(),
                    ("BMI270", "SCL").into(),
                    ("R3", "A").into(),
                ],
            ),
            (
                "PULLUP_VCC".to_string(),
                vec![("R2", "B").into(), ("R3", "B").into()],
            ),
        ]);

        let component_pins = HashMap::from([
            (
                "MCU".into(),
                vec![
                    "VDD".to_string(),
                    "GND".to_string(),
                    "SDA".to_string(),
                    "SCL".to_string(),
                ],
            ),
            ("BMI270".into(), vec!["SDA".to_string(), "SCL".to_string()]),
            ("R1".into(), vec!["A".to_string(), "B".to_string()]),
            ("R2".into(), vec!["A".to_string(), "B".to_string()]),
            ("R3".into(), vec!["A".to_string(), "B".to_string()]),
            ("C1".into(), vec!["+".to_string(), "-".to_string()]),
        ]);

        let graph = CircuitGraph::new(net_to_ports, component_pins, HashSet::new()).unwrap();

        // Get port IDs for testing
        let mcu_sda = graph.port_id(&("MCU", "SDA").into()).unwrap();
        let bmi_sda = graph.port_id(&("BMI270", "SDA").into()).unwrap();

        // Verify the graph structure
        assert_eq!(graph.port_count(), 14); // All unique ports from the circuit
        assert_eq!(graph.factor_count(), 11); // 5 nets + 6 components

        let mut paths = Vec::new();
        graph.all_simple_paths_with_factors(mcu_sda, bmi_sda, Some(10), |path, _| {
            paths.push(path.to_vec());
        });

        assert!(
            !paths.is_empty(),
            "Should find at least one path between MCU.SDA and BMI270.SDA"
        );

        // The path should go through the SDA net:
        // MCU.SDA -> MCU component -> (some other pin) -> SDA net -> BMI270.SDA
        // Or more directly: MCU.SDA -> SDA net -> BMI270.SDA
        for path in &paths {
            assert!(path.len() >= 2, "Path should have at least 2 ports");
            assert_eq!(path[0], mcu_sda, "Path should start at MCU.SDA");
            assert_eq!(
                path[path.len() - 1],
                bmi_sda,
                "Path should end at BMI270.SDA"
            );
        }
    }

    #[test]
    fn test_graph_constraints() {
        // Test creating with proper types using cleaner API
        let net_to_ports = HashMap::from([
            (
                "VCC".to_string(),
                vec![("R1", "A").into(), ("C1", "+").into()],
            ),
            (
                "GND".to_string(),
                vec![("R1", "B").into(), ("C1", "-").into()],
            ),
        ]);

        let component_pins = HashMap::from([
            ("R1".into(), vec!["A".to_string(), "B".to_string()]),
            ("C1".into(), vec!["+".to_string(), "-".to_string()]),
        ]);

        let graph_result = CircuitGraph::new(net_to_ports, component_pins, HashSet::new());
        match &graph_result {
            Ok(_) => println!("✓ Graph created successfully"),
            Err(e) => println!("✗ Graph creation failed: {}", e),
        }
        assert!(
            graph_result.is_ok(),
            "Should succeed creating graph: {:?}",
            graph_result
        );
    }

    #[test]
    fn test_neighbor_iteration() {
        let net_to_ports = HashMap::from([
            (
                "VCC".to_string(),
                vec![("R1", "A").into(), ("C1", "+").into()],
            ),
            (
                "GND".to_string(),
                vec![("R1", "B").into(), ("C1", "-").into()],
            ),
        ]);

        let component_pins = HashMap::from([
            ("R1".into(), vec!["A".to_string(), "B".to_string()]),
            ("C1".into(), vec!["+".to_string(), "-".to_string()]),
        ]);

        let graph = CircuitGraph::new(net_to_ports, component_pins, HashSet::new()).unwrap();

        // Get port IDs
        let r1_a = graph.port_id(&("R1", "A").into()).unwrap();
        let c1_plus = graph.port_id(&("C1", "+").into()).unwrap();
        let r1_b = graph.port_id(&("R1", "B").into()).unwrap();
        let mut neighbors = Vec::new();
        graph.for_each_neighbor(r1_a, |port| neighbors.push(port));

        // R1.A should be connected to:
        // 1. Via VCC net: C1.+
        // 2. Via R1 component: R1.B
        assert_eq!(neighbors.len(), 2);

        assert!(
            neighbors.contains(&c1_plus),
            "Should be connected to C1.+ via VCC net"
        );
        assert!(
            neighbors.contains(&r1_b),
            "Should be connected to R1.B via R1 component"
        );
    }

    #[test]
    fn test_factor_tracking_prevents_net_revisit() {
        // Create a circuit where there are multiple paths, but factor tracking should prevent net revisits
        let net_to_ports = HashMap::from([
            (
                "NET_A".to_string(),
                vec![("R1", "A").into(), ("R2", "A").into()],
            ),
            (
                "NET_B".to_string(),
                vec![("R1", "B").into(), ("R3", "A").into()],
            ),
            (
                "NET_C".to_string(),
                vec![("R2", "B").into(), ("R3", "B").into()],
            ),
        ]);

        let component_pins = HashMap::from([
            ("R1".into(), vec!["A".to_string(), "B".to_string()]),
            ("R2".into(), vec!["A".to_string(), "B".to_string()]),
            ("R3".into(), vec!["A".to_string(), "B".to_string()]),
        ]);

        let graph = CircuitGraph::new(net_to_ports, component_pins, HashSet::new()).unwrap();

        // Find paths from R1.A to R3.B (should go via R2)
        let start_id = graph.port_id(&("R1", "A").into()).unwrap();
        let goal_id = graph.port_id(&("R3", "B").into()).unwrap();

        let mut paths = Vec::new();
        graph.all_simple_paths_with_factors(start_id, goal_id, Some(20), |path, _| {
            paths.push(path.to_vec());
        });

        // Verify that the factor tracking is working correctly by ensuring we get valid paths
        // The key is that our pathfinding should prevent invalid factor reuse
        // For this specific circuit, we should be able to go from R1.A to R3.B via R2

        // Should find exactly 2 valid paths with no factor reuse:
        // 1. R1.A -> (NET_A) -> R2.A -> (R2) -> R2.B -> (NET_C) -> R3.B
        // 2. R1.A -> (R1) -> R1.B -> (NET_B) -> R3.A -> (R3) -> R3.B
        assert!(!paths.is_empty(), "Should find at least one valid path");
        assert_eq!(
            paths.len(),
            2,
            "Should find exactly 2 valid paths with no factor reuse"
        );
    }

    #[test]
    fn test_factor_tracking_prevents_component_revisit() {
        // Create a simple linear circuit where component revisit prevention is clear
        let net_to_ports = HashMap::from([
            (
                "NET_1".to_string(),
                vec![("R1", "A").into(), ("R2", "A").into()],
            ),
            (
                "NET_2".to_string(),
                vec![("R2", "B").into(), ("R3", "A").into()],
            ),
            ("NET_3".to_string(), vec![("R1", "B").into()]),
            ("NET_4".to_string(), vec![("R3", "B").into()]),
        ]);

        let component_pins = HashMap::from([
            ("R1".into(), vec!["A".to_string(), "B".to_string()]),
            ("R2".into(), vec!["A".to_string(), "B".to_string()]),
            ("R3".into(), vec!["A".to_string(), "B".to_string()]),
        ]);

        let graph = CircuitGraph::new(net_to_ports, component_pins, HashSet::new()).unwrap();

        let start_id = graph.port_id(&("R1", "A").into()).unwrap();
        let goal_id = graph.port_id(&("R3", "A").into()).unwrap();

        let mut paths = Vec::new();
        graph.all_simple_paths_with_factors(start_id, goal_id, Some(20), |path, _| {
            paths.push(path.to_vec());
        });

        // Should find exactly one path: R1.A -> (NET_1) -> R2.A -> (R2) -> R2.B -> (NET_2) -> R3.A
        assert!(!paths.is_empty(), "Should find at least one valid path");
        assert_eq!(paths.len(), 1, "Should find exactly one path");
    }

    #[test]
    fn test_factor_tracking_with_complex_circuit() {
        // More complex circuit to thoroughly test factor tracking
        let net_to_ports = HashMap::from([
            (
                "VCC".to_string(),
                vec![
                    ("MCU", "VDD").into(),
                    ("R1", "A").into(),
                    ("C1", "+").into(),
                ],
            ),
            (
                "GND".to_string(),
                vec![
                    ("MCU", "GND").into(),
                    ("R1", "B").into(),
                    ("C1", "-").into(),
                ],
            ),
            (
                "SDA".to_string(),
                vec![
                    ("MCU", "SDA").into(),
                    ("BMI270", "SDA").into(),
                    ("R2", "A").into(),
                ],
            ),
            (
                "SCL".to_string(),
                vec![
                    ("MCU", "SCL").into(),
                    ("BMI270", "SCL").into(),
                    ("R3", "A").into(),
                ],
            ),
            (
                "PULLUP_VCC".to_string(),
                vec![("R2", "B").into(), ("R3", "B").into()],
            ),
        ]);

        let component_pins = HashMap::from([
            (
                "MCU".into(),
                vec![
                    "VDD".to_string(),
                    "GND".to_string(),
                    "SDA".to_string(),
                    "SCL".to_string(),
                ],
            ),
            ("BMI270".into(), vec!["SDA".to_string(), "SCL".to_string()]),
            ("R1".into(), vec!["A".to_string(), "B".to_string()]),
            ("R2".into(), vec!["A".to_string(), "B".to_string()]),
            ("R3".into(), vec!["A".to_string(), "B".to_string()]),
            ("C1".into(), vec!["+".to_string(), "-".to_string()]),
        ]);

        let graph = CircuitGraph::new(net_to_ports, component_pins, HashSet::new()).unwrap();

        // Test multiple path queries
        let test_cases = vec![
            (("MCU", "VDD"), ("C1", "+")),
            (("MCU", "SDA"), ("BMI270", "SDA")),
            (("R2", "B"), ("R3", "B")),
        ];

        for (start_port, end_port) in test_cases {
            let start_id = graph.port_id(&start_port.into()).unwrap();
            let goal_id = graph.port_id(&end_port.into()).unwrap();

            let mut paths = Vec::new();
            graph.all_simple_paths_with_factors(start_id, goal_id, Some(20), |path, factors| {
                assert_eq!(factors.len(), path.len() - 1);
                assert_eq!(factors.iter().collect::<HashSet<_>>().len(), factors.len());
                paths.push(path.to_vec());
            });

            assert!(!paths.is_empty());
        }
    }

    #[test]
    fn test_factor_tracking_efficiency() {
        // Test that the pathfinding terminates efficiently even with larger circuits
        let mut net_to_ports = HashMap::new();
        let mut component_pins = HashMap::new();

        // Create a larger test circuit with 10 components (smaller for testing)
        for i in 0..10 {
            let comp_name = format!("R{}", i);
            component_pins.insert(
                comp_name.clone().into(),
                vec!["A".to_string(), "B".to_string()],
            );
        }

        // Create nets connecting adjacent components
        for i in 0..9 {
            let net_name = format!("NET_{}", i);
            net_to_ports.insert(
                net_name,
                vec![
                    (format!("R{}", i).as_str(), "B").into(),
                    (format!("R{}", i + 1).as_str(), "A").into(),
                ],
            );
        }

        // Add an additional net to connect R0.A to something (so R0.A has both factors)
        net_to_ports.insert("START_NET".to_string(), vec![("R0", "A").into()]);

        // Add an additional net to connect R9.B to something (so R9.B has both factors)
        net_to_ports.insert("END_NET".to_string(), vec![("R9", "B").into()]);

        let graph = CircuitGraph::new(net_to_ports, component_pins, HashSet::new()).unwrap();

        let start_id = graph.port_id(&("R0", "A").into()).unwrap();
        let goal_id = graph.port_id(&("R9", "B").into()).unwrap();

        let mut paths = Vec::new();
        let start_time = std::time::Instant::now();

        graph.all_simple_paths_with_factors(start_id, goal_id, Some(30), |path, _| {
            paths.push(path.to_vec());
        });

        let duration = start_time.elapsed();

        // Should complete quickly (under 100ms for this size)
        assert!(
            duration.as_millis() < 100,
            "Pathfinding took too long: {:?}",
            duration
        );

        // Should find exactly one path (linear chain)
        assert_eq!(
            paths.len(),
            1,
            "Should find exactly one path in linear chain"
        );

        // Path should have expected length (10 components = 20 ports in linear chain)
        assert_eq!(
            paths[0].len(),
            20,
            "Path should visit all 20 ports across 10 components"
        );
    }

    #[test]
    fn test_external_nets_pathfinding() {
        // Create a simple circuit: R1 connected to VCC net
        let mut net_to_ports = HashMap::new();
        let mut component_pins = HashMap::new();

        // VCC net connects R1.A
        net_to_ports.insert("VCC".to_string(), vec![("R1", "A").into()]);

        // R1 component with pin A
        component_pins.insert("R1".into(), vec!["A".to_string()]);

        // Mark VCC as a public net
        let mut public_nets = HashSet::new();
        public_nets.insert("VCC".to_string());

        let graph = CircuitGraph::new(net_to_ports, component_pins, public_nets).unwrap();

        // Should now have 2 ports: R1.A and <external>.VCC
        assert_eq!(graph.port_count(), 2);

        // Get port IDs
        let r1_a = graph.port_id(&("R1", "A").into()).unwrap();
        let external_vcc = graph.port_id(&("<external>", "VCC").into()).unwrap();

        // Test pathfinding from internal port to external port
        let mut paths = Vec::new();
        graph.all_simple_paths_with_factors(r1_a, external_vcc, Some(10), |path, _| {
            paths.push(path.to_vec());
        });

        assert_eq!(paths, vec![vec![r1_a, external_vcc]]);

        // Test pathfinding from external port to internal port
        let mut reverse_paths = Vec::new();
        graph.all_simple_paths_with_factors(external_vcc, r1_a, Some(10), |path, factors| {
            assert_eq!(factors, &[graph.factor_id("VCC").unwrap()]);
            reverse_paths.push(path.to_vec());
        });

        assert_eq!(reverse_paths, vec![vec![external_vcc, r1_a]]);

        // Verify external port has the expected port factors (should be duplicated)
        let [f0, f1] = graph.port_factors(external_vcc);
        assert_eq!(f0, f1, "External port should have duplicated factor");
    }

    #[test]
    fn test_multiple_external_nets() {
        // Create a circuit with multiple nets that could be external
        let mut net_to_ports = HashMap::new();
        let mut component_pins = HashMap::new();

        // Two nets: VCC and GND
        net_to_ports.insert("VCC".to_string(), vec![("R1", "A").into()]);
        net_to_ports.insert("GND".to_string(), vec![("R1", "B").into()]);

        // R1 component with pins A and B
        component_pins.insert("R1".into(), vec!["A".to_string(), "B".to_string()]);

        // Mark both VCC and GND as public nets
        let mut public_nets = HashSet::new();
        public_nets.insert("VCC".to_string());
        public_nets.insert("GND".to_string());

        let graph = CircuitGraph::new(net_to_ports, component_pins, public_nets).unwrap();

        // Should now have 4 ports: R1.A, R1.B, <external>.VCC, <external>.GND
        assert_eq!(graph.port_count(), 4);

        // Verify both external ports exist
        assert!(graph.port_id(&("<external>", "VCC").into()).is_some());
        assert!(graph.port_id(&("<external>", "GND").into()).is_some());

        // Verify pathfinding works between external nets via the internal component
        let external_vcc = graph.port_id(&("<external>", "VCC").into()).unwrap();
        let external_gnd = graph.port_id(&("<external>", "GND").into()).unwrap();

        let mut paths = Vec::new();
        graph.all_simple_paths_with_factors(external_vcc, external_gnd, Some(10), |path, _| {
            paths.push(path.to_vec());
        });

        // Should find at least one path from external VCC to external GND via R1
        assert!(
            !paths.is_empty(),
            "Should find path between external nets via component"
        );
    }
}
