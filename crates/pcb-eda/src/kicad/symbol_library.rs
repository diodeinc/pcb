use crate::Symbol;
use anyhow::{Result, anyhow};
use pcb_sexpr::kicad::symbol::property_name_value;
use pcb_sexpr::{Sexpr, SexprKind, parse};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use tracing::{instrument, warn};

use super::metadata::is_primary_property;
use super::symbol::{KicadSymbol, description_from_properties, parse_symbol};
use super::symbol_check::SymbolIssue;

/// Location of a symbol in the source file
#[derive(Debug, Clone)]
struct SymbolLocation {
    /// Index into `KicadSymbolLibrary.sources`
    source_idx: usize,
    /// Byte range in the source content
    range: Range<usize>,
}

/// A KiCad symbol library that can contain multiple symbols.
///
/// Uses lazy parsing: on construction, only scans for symbol names and byte ranges.
/// Actual S-expr parsing happens on-demand when symbols are requested.
pub struct KicadSymbolLibrary {
    /// Raw source contents (one entry for a flat library file, many for `.kicad_symdir`)
    sources: Vec<String>,
    /// Map from symbol name to its location in the file (BTreeMap for deterministic iteration order)
    symbol_locations: BTreeMap<String, SymbolLocation>,
    /// Cache of already-parsed and resolved symbols
    resolved_cache: RwLock<HashMap<String, Arc<KicadSymbol>>>,
    /// What KiCad refuses to load in the library, checked once.
    pub(super) unloadable: OnceLock<Vec<SymbolIssue>>,
    /// The `(version ...)` stamp from the library header, if declared.
    format_version: Option<i32>,
}

/// Read the `(version NNNN)` stamp from the header of a `(kicad_symbol_lib …)`
/// file without parsing it: scan only the text before the first symbol.
pub(super) fn scan_format_version(source: &str) -> Option<i32> {
    let head = source.trim_start().strip_prefix("(kicad_symbol_lib")?;
    let head = &head[..head.find("(symbol").unwrap_or(head.len())];
    let rest = head.split_once("(version")?.1;
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

impl KicadSymbolLibrary {
    /// Parse a KiCad symbol library from one or more source strings.
    ///
    /// A flat `.kicad_sym` library provides one source string; a split
    /// `.kicad_symdir` library provides one source string per symbol file.
    pub fn from_sources(sources: Vec<String>) -> Result<Self> {
        if sources.is_empty() {
            return Err(anyhow!("No symbol library sources provided"));
        }

        let mut symbol_locations = BTreeMap::new();
        for (source_idx, content) in sources.iter().enumerate() {
            for (name, location) in scan_symbol_locations(content, source_idx)? {
                symbol_locations.insert(name, location);
            }
        }

        let format_version = sources
            .first()
            .and_then(|source| scan_format_version(source));
        Ok(KicadSymbolLibrary {
            sources,
            symbol_locations,
            resolved_cache: RwLock::new(HashMap::new()),
            unloadable: OnceLock::new(),
            format_version,
        })
    }

    /// The KiCad symbol-library format version declared in the file header.
    pub fn format_version(&self) -> Option<i32> {
        self.format_version
    }

    /// Parse a KiCad symbol library from a string: only symbol names and byte
    /// ranges are scanned here, each symbol is parsed when first requested.
    pub fn from_string(content: impl Into<String>) -> Result<Self> {
        Self::from_sources(vec![content.into()])
    }

    /// Load a flat `.kicad_sym` file or a split `.kicad_symdir` directory.
    pub fn from_file(path: &Path) -> Result<Self> {
        let sources = library_paths(path)?
            .iter()
            .map(|path| {
                fs::read_to_string(path)
                    .map_err(|err| anyhow!("Failed to read {}: {err}", path.display()))
            })
            .collect::<Result<_>>()?;
        Self::from_sources(sources)
            .map_err(|err| anyhow!("Failed to parse symbol library {}: {err}", path.display()))
    }

    /// The library's source texts, in the order given to [`Self::from_sources`].
    pub fn sources(&self) -> &[String] {
        &self.sources
    }

    /// Symbol `name` as written: its source index, its byte offset in that
    /// source, and a fresh parse, whose spans are relative to that offset.
    /// Only what loading resolves is cached, so checking every symbol of the
    /// library leaves none of them parsed.
    pub(super) fn definition(&self, name: &str) -> Result<Option<(usize, usize, Arc<Sexpr>)>> {
        let Some(location) = self.symbol_locations.get(name) else {
            return Ok(None);
        };
        if let Ok(cache) = self.resolved_cache.read()
            && let Some(cached) = cache.get(name)
            && cached.extends().is_none()
            && let Some(raw) = &cached.raw_sexp
        {
            return Ok(Some((
                location.source_idx,
                location.range.start,
                Arc::clone(raw),
            )));
        }
        let text = &self.sources[location.source_idx][location.range.clone()];
        Ok(Some((
            location.source_idx,
            location.range.start,
            Arc::new(parse(text)?),
        )))
    }

    /// Check if a symbol exists in this library
    pub fn has_symbol(&self, name: &str) -> bool {
        self.symbol_locations.contains_key(name)
    }

    /// Get the names of all symbols in the library
    pub fn symbol_names(&self) -> Vec<&str> {
        self.symbol_locations.keys().map(|s| s.as_str()).collect()
    }

    /// Get a symbol by name with lazy parsing and extends resolution.
    ///
    /// This is the primary way to retrieve symbols. It parses the symbol
    /// on-demand from the raw content and resolves any extends chain.
    #[instrument(name = "get_symbol", skip(self), fields(symbol = %name))]
    pub fn get_symbol_lazy(&self, name: &str) -> Result<Option<KicadSymbol>> {
        Ok(self.resolved(name)?.map(|symbol| (*symbol).clone()))
    }

    /// Symbol `name` as loading resolves it, shared with the cache.
    pub(super) fn resolved(&self, name: &str) -> Result<Option<Arc<KicadSymbol>>> {
        self.get_symbol_with_chain(name, &mut std::collections::HashSet::new())
    }

    /// Internal helper that tracks the extends chain to detect cycles.
    fn get_symbol_with_chain(
        &self,
        name: &str,
        chain: &mut std::collections::HashSet<String>,
    ) -> Result<Option<Arc<KicadSymbol>>> {
        // Check cache first (read lock)
        {
            let cache = self
                .resolved_cache
                .read()
                .map_err(|e| anyhow!("Cache read lock poisoned: {}", e))?;
            if let Some(cached) = cache.get(name) {
                return Ok(Some(Arc::clone(cached)));
            }
        }

        // Parse just this symbol's substring
        let Some((_, _, definition)) = self.definition(name)? else {
            return Ok(None);
        };
        let base_symbol = parse_symbol(definition)?;

        // Check for circular extends
        if chain.contains(name) {
            // Break cycle by returning symbol without parent resolution
            return Ok(Some(Arc::new(base_symbol)));
        }

        // Add to chain before resolving extends
        chain.insert(name.to_string());

        // Merge into the parent, itself resolved through its own extends
        // chain; a parent that is not found leaves the child as it is, and
        // KiCad ignores an empty `extends`.
        let parent = match base_symbol.extends().filter(|parent| !parent.is_empty()) {
            Some(parent_name) => self.get_symbol_with_chain(parent_name, chain)?,
            None => None,
        };
        let resolved = Arc::new(match parent {
            Some(parent) => merge_symbols(&parent, &base_symbol),
            None => base_symbol,
        });

        // Cache and return (write lock)
        {
            let mut cache = self
                .resolved_cache
                .write()
                .map_err(|e| anyhow!("Cache write lock poisoned: {}", e))?;
            cache.insert(name.to_string(), Arc::clone(&resolved));
        }
        Ok(Some(resolved))
    }

    /// Convert all symbols to the generic Symbol type with lazy resolution
    pub fn into_symbols_lazy(self) -> Result<Vec<Symbol>> {
        let names: Vec<String> = self.symbol_locations.keys().cloned().collect();
        let mut result = Vec::with_capacity(names.len());

        for name in names {
            if let Some(resolved) = self.get_symbol_lazy(&name)? {
                result.push(resolved.into());
            }
        }

        Ok(result)
    }

    /// Get a specific symbol with lazy resolution and convert to generic Symbol type
    pub fn get_symbol_lazy_as_eda(&self, name: &str) -> Result<Option<Symbol>> {
        Ok(self.get_symbol_lazy(name)?.map(|s| s.into()))
    }
}

/// Merge two symbol S-expressions, with child overriding parent except for the
/// `inherited` properties
fn merge_symbol_sexprs(parent_sexp: &Sexpr, child_sexp: &Sexpr, inherited: &[&str]) -> Sexpr {
    // Both should be lists starting with "symbol"
    let parent_list = match &parent_sexp.kind {
        SexprKind::List(items) => items,
        _ => return child_sexp.clone(),
    };

    let child_list = match &child_sexp.kind {
        SexprKind::List(items) => items,
        _ => return child_sexp.clone(),
    };

    // Get the parent and child symbol names
    let parent_name = match parent_list.get(1) {
        Some(s) => match &s.kind {
            SexprKind::Symbol(name) | SexprKind::String(name) => name.clone(),
            _ => "Unknown".to_string(),
        },
        _ => "Unknown".to_string(),
    };

    let child_name = match child_list.get(1) {
        Some(s) => match &s.kind {
            SexprKind::Symbol(name) | SexprKind::String(name) => name.clone(),
            _ => "Unknown".to_string(),
        },
        _ => "Unknown".to_string(),
    };

    // Start with parent items, but skip the "symbol" and name
    let mut merged_items = vec![
        Sexpr::symbol("symbol"),
        child_list
            .get(1)
            .cloned()
            .unwrap_or_else(|| Sexpr::symbol("Unknown")),
    ];

    // Child items keyed for override lookup but kept in source order: a hash
    // map here reorders the flattened symbol on every run, which downstream
    // writers see as a real change to the schematic.
    let mut child_props: Vec<(String, Sexpr)> = Vec::new();
    let mut child_symbols: Vec<Sexpr> = Vec::new();
    let mut has_child_in_bom = false;

    for item in child_list.iter().skip(2) {
        if let SexprKind::List(prop_items) = &item.kind
            && let Some(first) = prop_items.first()
            && let SexprKind::Symbol(prop_type) = &first.kind
        {
            match prop_type.as_str() {
                "extends" => continue, // Skip extends in merged output
                "property" => {
                    if let Some(key) =
                        property_name_value(prop_items).and_then(|(k, _)| k.as_atom())
                        && !inherited.contains(&key)
                    {
                        push_child_item(&mut child_props, key.to_string(), item.clone());
                    }
                }
                "in_bom" => {
                    has_child_in_bom = true;
                    push_child_item(&mut child_props, "in_bom".to_string(), item.clone());
                }
                s if s.starts_with("symbol") => {
                    // This is a symbol section (like "symbol_0_1")
                    child_symbols.push(item.clone());
                }
                _ => {
                    // Other properties
                    push_child_item(&mut child_props, prop_type.clone(), item.clone());
                }
            }
        }
    }

    // Add parent properties that aren't overridden by child
    for item in parent_list.iter().skip(2) {
        if let SexprKind::List(prop_items) = &item.kind
            && let Some(first) = prop_items.first()
            && let SexprKind::Symbol(prop_type) = &first.kind
        {
            match prop_type.as_str() {
                "property" => {
                    if let Some(key) =
                        property_name_value(prop_items).and_then(|(k, _)| k.as_atom())
                        && !child_props.iter().any(|(existing, _)| existing == key)
                    {
                        merged_items.push(item.clone());
                    }
                }
                "in_bom" => {
                    if !has_child_in_bom {
                        merged_items.push(item.clone());
                    }
                }
                s if s.starts_with("symbol") => {
                    // Skip parent symbol sections if child has any
                    if child_symbols.is_empty() {
                        // Rename parent sub-symbol to match child symbol name
                        if let SexprKind::List(symbol_items) = &item.kind {
                            let mut symbol_items = symbol_items.clone();
                            if let Some(symbol_name_expr) = symbol_items.get_mut(1) {
                                match &symbol_name_expr.kind {
                                    SexprKind::Symbol(symbol_name)
                                        if symbol_name.starts_with(&parent_name) =>
                                    {
                                        // Replace parent name with child name in sub-symbol name
                                        let suffix = &symbol_name[parent_name.len()..];
                                        *symbol_name_expr =
                                            Sexpr::symbol(format!("{child_name}{suffix}"));
                                    }
                                    SexprKind::String(symbol_name)
                                        if symbol_name.starts_with(&parent_name) =>
                                    {
                                        // Replace parent name with child name in sub-symbol name
                                        let suffix = &symbol_name[parent_name.len()..];
                                        *symbol_name_expr =
                                            Sexpr::string(format!("{child_name}{suffix}"));
                                    }
                                    _ => {}
                                }
                            }
                            merged_items.push(Sexpr::list(symbol_items));
                        } else {
                            merged_items.push(item.clone());
                        }
                    }
                }
                _ => {
                    if !child_props
                        .iter()
                        .any(|(existing, _)| existing == prop_type)
                    {
                        merged_items.push(item.clone());
                    }
                }
            }
        }
    }

    // Add all child properties, in the child's own order
    for (_, prop) in child_props {
        merged_items.push(prop);
    }

    // Add child symbol sections
    for sym in child_symbols {
        merged_items.push(sym);
    }

    Sexpr::list(merged_items)
}

/// Record a child item under its key, replacing an earlier item with the same
/// key in place so the child's first mention decides the position.
fn push_child_item(items: &mut Vec<(String, Sexpr)>, key: String, item: Sexpr) {
    match items.iter_mut().find(|(existing, _)| *existing == key) {
        Some(entry) => entry.1 = item,
        None => items.push((key, item)),
    }
}

/// The files of a library: the file itself, or the sorted `.kicad_sym` files
/// of a split `.kicad_symdir` directory.
pub fn library_paths(path: &Path) -> Result<Vec<PathBuf>> {
    if !path.is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(path)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "kicad_sym") {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

/// Scan content for symbol locations without parsing S-expressions.
///
/// Returns a map from symbol name to its byte range.
#[instrument(name = "scan_symbols", skip(content), fields(content_len = content.len()))]
fn scan_symbol_locations(
    content: &str,
    source_idx: usize,
) -> Result<BTreeMap<String, SymbolLocation>> {
    let bytes = content.as_bytes();
    let mut locations = BTreeMap::new();

    for range in pcb_sexpr::scan::children(content) {
        if pcb_sexpr::scan::head(content, range.start) != "symbol" {
            continue;
        }
        let mut name_start = range.start + "(symbol".len();
        while name_start < range.end && bytes[name_start].is_ascii_whitespace() {
            name_start += 1;
        }
        if name_start >= range.end {
            continue;
        }
        let name = if bytes[name_start] == b'"' {
            let start = name_start + 1;
            let mut end = start;
            while end < range.end && bytes[end] != b'"' {
                end += if bytes[end] == b'\\' && end + 1 < range.end {
                    2
                } else {
                    1
                };
            }
            content[start..end].to_string()
        } else {
            let mut end = name_start;
            while end < range.end && !bytes[end].is_ascii_whitespace() && bytes[end] != b')' {
                end += 1;
            }
            content[name_start..end].to_string()
        };
        locations.insert(name, SymbolLocation { source_idx, range });
    }

    Ok(locations)
}

/// Merge parent and child symbols (child overrides parent)
fn merge_symbols(parent: &KicadSymbol, child: &KicadSymbol) -> KicadSymbol {
    let mut merged = parent.clone();

    // Override with child's values
    merged.name = child.name.clone();
    merged.extends = child.extends.clone();

    // Jumper metadata always comes from the parent: KiCad's LIB_SYMBOL::Flatten()
    // never transfers a derived symbol's own jumper fields, so any declared on a
    // derived symbol are ignored.

    // Like Flatten(), an empty built-in field on the child keeps the parent's:
    // KiCad writes every one of them on save, set or not. An empty custom
    // field is a real value and overrides.
    let inherited: Vec<&str> = child
        .properties
        .iter()
        .filter(|(key, value)| {
            value.is_empty() && is_primary_property(key) && parent.properties.contains_key(*key)
        })
        .map(|(key, _)| key.as_str())
        .collect();

    // Override properties that are explicitly set in child
    if !child.reference.is_empty() {
        merged.reference = child.reference.clone();
    }

    if !child.footprint.is_empty() {
        merged.footprint = child.footprint.clone();
    }

    if !child.pins.is_empty() {
        merged.pins = child.pins.clone();
        merged.native_stack_groups = child.native_stack_groups.clone();
    }

    if child.mpn.is_some() {
        merged.mpn = child.mpn.clone();
    }

    if child.manufacturer.is_some() {
        merged.manufacturer = child.manufacturer.clone();
    }

    if child.datasheet_url.is_some() && !inherited.contains(&"Datasheet") {
        merged.datasheet_url = child.datasheet_url.clone();
    }

    // Merge properties - child properties override parent
    for (key, value) in &child.properties {
        if !inherited.contains(&key.as_str()) {
            merged.properties.insert(key.clone(), value.clone());
        }
    }
    merged.description = description_from_properties(&merged.properties);

    // Merge distributors
    for (dist, part) in &child.distributors {
        if let Some(parent_part) = merged.distributors.get_mut(dist) {
            if !part.part_number.is_empty() {
                parent_part.part_number = part.part_number.clone();
            }
            if !part.url.is_empty() {
                parent_part.url = part.url.clone();
            }
        } else {
            merged.distributors.insert(dist.clone(), part.clone());
        }
    }

    // Presence, not the defaulted boolean value, decides whether to override.
    if child
        .raw_sexp
        .as_ref()
        .is_some_and(|sexp| sexp.find_list("in_bom").is_some())
    {
        merged.in_bom = child.in_bom;
    }

    // Merge raw S-expressions if both have them
    if let (Some(parent_sexp), Some(child_sexp)) = (&parent.raw_sexp, &child.raw_sexp) {
        merged.raw_sexp = Some(Arc::new(merge_symbol_sexprs(
            parent_sexp,
            child_sexp,
            &inherited,
        )));
    } else if child.raw_sexp.is_some() {
        merged.raw_sexp = child.raw_sexp.clone();
    }

    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_keep_symbol_relative_spans() {
        let source = r#"(kicad_symbol_lib (version 20241209)
            (symbol "Base" (property "Value" "(symbol not-a-definition)"))
            (symbol "Child" (extends "Base")))"#;
        let library = KicadSymbolLibrary::from_string(source).unwrap();
        assert_eq!(library.symbol_names(), ["Base", "Child"]);
        let (source_idx, offset, definition) = library.definition("Child").unwrap().unwrap();
        assert_eq!(source_idx, 0);
        assert_eq!(offset, source.find("(symbol \"Child\"").unwrap());
        assert_eq!(definition.span.start, 0);
        let parent = &definition.find_list("extends").unwrap()[1];
        assert_eq!(
            &source[offset + parent.span.start..offset + parent.span.end],
            "\"Base\""
        );
        let child = library.get_symbol_lazy("Child").unwrap().unwrap();
        assert_eq!(
            child.metadata().primary.value.as_deref(),
            Some("(symbol not-a-definition)")
        );
    }

    #[test]
    fn kicad_accepts_duplicate_names_private_properties_and_empty_extends() {
        let source = r#"(kicad_symbol_lib (version 20241209)
            (symbol "U" (property "Value" "first"))
            (symbol "U" (property private "Value" "last") (property private "Note" "n"))
            (symbol "C" (extends "") (property "Value" "C"))) (symbol "T")"#;
        let library = KicadSymbolLibrary::from_string(source).unwrap();
        assert_eq!(library.symbol_names(), ["C", "U"]);
        let last = library.get_symbol_lazy("U").unwrap().unwrap();
        assert_eq!(last.properties()["Value"], "last");
        assert_eq!(last.properties()["Note"], "n");
        assert!(!last.properties().contains_key("private"));
        let child = library.get_symbol_lazy("C").unwrap().unwrap();
        assert_eq!(child.properties().len(), 1);
    }

    #[test]
    fn test_parse_multi_symbol_library() {
        let content = r#"(kicad_symbol_lib
            (symbol "Symbol1"
                (property "Reference" "U" (at 0 0 0))
                (symbol "Symbol1_0_1"
                    (pin input line (at 0 0 0) (length 2.54)
                        (name "A" (effects (font (size 1.27 1.27))))
                        (number "1" (effects (font (size 1.27 1.27))))
                    )
                )
            )
            (symbol "Symbol2"
                (property "Reference" "U" (at 0 0 0))
                (symbol "Symbol2_0_1"
                    (pin input line (at 0 0 0) (length 2.54)
                        (name "B" (effects (font (size 1.27 1.27))))
                        (number "2" (effects (font (size 1.27 1.27))))
                    )
                )
            )
        )"#;

        let lib = KicadSymbolLibrary::from_string(content).unwrap();
        assert_eq!(lib.symbol_names().len(), 2);
        assert!(lib.has_symbol("Symbol1"));
        assert!(lib.has_symbol("Symbol2"));
    }

    #[test]
    fn test_parse_split_symbol_library_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("VCC.kicad_sym"),
            r##"(kicad_symbol_lib
                (symbol "VCC"
                    (property "Reference" "#PWR" (at 0 0 0))
                )
            )"##,
        )
        .unwrap();
        fs::write(
            dir.path().join("GND.kicad_sym"),
            r##"(kicad_symbol_lib
                (symbol "GND"
                    (property "Reference" "#PWR" (at 0 0 0))
                )
            )"##,
        )
        .unwrap();

        let lib = KicadSymbolLibrary::from_file(dir.path()).unwrap();
        assert_eq!(lib.symbol_names(), vec!["GND", "VCC"]);
        assert!(lib.has_symbol("GND"));
        assert!(lib.has_symbol("VCC"));
    }

    #[test]
    fn test_resolve_extends_across_split_symbol_library_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("Base.kicad_sym"),
            r#"(kicad_symbol_lib
                (symbol "Base"
                    (property "Reference" "U" (at 0 0 0))
                    (property "Footprint" "Test:Base" (at 0 0 0))
                    (symbol "Base_0_1"
                        (pin input line (at 0 0 0) (length 2.54)
                            (name "IN")
                            (number "1")
                        )
                    )
                )
            )"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("Child.kicad_sym"),
            r#"(kicad_symbol_lib
                (symbol "Child"
                    (extends "Base")
                    (property "Reference" "U" (at 0 0 0))
                )
            )"#,
        )
        .unwrap();

        let lib = KicadSymbolLibrary::from_file(dir.path()).unwrap();
        let child = lib.get_symbol_lazy("Child").unwrap().unwrap();
        assert_eq!(child.pins().len(), 1);
        assert_eq!(child.pins()[0].number, "1");
        assert_eq!(
            child.properties().get("Footprint").map(String::as_str),
            Some("Test:Base")
        );
    }

    #[test]
    fn scans_top_level_symbol_names_however_they_are_written() {
        let content = r#"(kicad_symbol_lib
            (symbol "BM04B-SRSS-TB_LF__SN_" (property "Reference" "J" (at 0 0 0)))
            (symbol "Another_Part_")
            (symbol
                "TYPE-C24PQT"
                (property "Value" "TYPE-C24PQT" (at 0 0 0)))
            (symbol "MyComponent"
                (symbol "MyComponent_0_1"
                    (pin input line (at 0 0 0) (length 2.54) (name "A") (number "1")))))"#;
        let lib = KicadSymbolLibrary::from_string(content).unwrap();
        assert_eq!(
            lib.symbol_names(),
            [
                "Another_Part_",
                "BM04B-SRSS-TB_LF__SN_",
                "MyComponent",
                "TYPE-C24PQT"
            ]
        );
        assert_eq!(
            lib.get_symbol_lazy("TYPE-C24PQT").unwrap().unwrap().name(),
            "TYPE-C24PQT"
        );
    }

    #[test]
    fn test_extends_basic() {
        let content = r#"(kicad_symbol_lib
            (symbol "BaseSymbol"
                (property "Value" "Base" (at 0 0 0))
                (property "Footprint" "BaseFootprint" (at 0 0 0))
                (symbol "BaseSymbol_0_1"
                    (pin input line (at 0 0 0) (length 2.54)
                        (name "A" (effects (font (size 1.27 1.27))))
                        (number "1" (effects (font (size 1.27 1.27))))
                    )
                )
            )
            (symbol "ExtendedSymbol"
                (extends "BaseSymbol")
                (property "Value" "Extended" (at 0 0 0))
            )
        )"#;

        let lib = KicadSymbolLibrary::from_string(content).unwrap();
        assert_eq!(lib.symbol_names().len(), 2);

        let extended = lib.get_symbol_lazy("ExtendedSymbol").unwrap().unwrap();
        assert_eq!(extended.name(), "ExtendedSymbol");
        assert_eq!(
            extended.properties.get("Value"),
            Some(&"Extended".to_string())
        );
        assert_eq!(extended.footprint, "BaseFootprint"); // Inherited
        assert_eq!(extended.pins.len(), 1); // Inherited
    }

    #[test]
    fn test_extends_override_properties() {
        let content = r#"(kicad_symbol_lib
            (symbol "Base"
                (in_bom yes)
                (property "Value" "BaseValue" (at 0 0 0))
                (property "Footprint" "BaseFootprint" (at 0 0 0))
                (property "Manufacturer_Name" "BaseMfg" (at 0 0 0))
                (property "ki_description" "Base description" (at 0 0 0))
            )
            (symbol "Child"
                (extends "Base")
                (property "Footprint" "ChildFootprint" (at 0 0 0))
                (property "Manufacturer_Name" "ChildMfg" (at 0 0 0))
                (property "NewProperty" "NewValue" (at 0 0 0))
            )
        )"#;

        let lib = KicadSymbolLibrary::from_string(content).unwrap();
        let child = lib.get_symbol_lazy("Child").unwrap().unwrap();

        // Check overridden properties
        assert_eq!(child.footprint, "ChildFootprint");
        assert_eq!(child.manufacturer, Some("ChildMfg".to_string()));

        // Check inherited properties
        assert_eq!(
            child.properties.get("Value"),
            Some(&"BaseValue".to_string())
        );
        assert_eq!(child.description, Some("Base description".to_string()));
        assert!(child.in_bom);

        // Check new property
        assert_eq!(
            child.properties.get("NewProperty"),
            Some(&"NewValue".to_string())
        );
    }

    #[test]
    fn extends_inherits_empty_built_in_fields_but_not_empty_custom_fields() {
        let content = r#"(kicad_symbol_lib
            (symbol "Base"
                (property "Reference" "L" (at -1.27 0 90))
                (property "Value" "Base" (at 0 0 0))
                (property "Footprint" "Lib:BaseFootprint" (at 0 0 0))
                (property "Datasheet" "base.pdf" (at 0 0 0))
                (property "Description" "Base description" (at 0 0 0))
                (property "Tolerance" "5%" (at 0 0 0))
            )
            (symbol "Child"
                (extends "Base")
                (property "Reference" "" (at 0 0 0))
                (property "Value" "Child" (at 0 0 0))
                (property "Footprint" "" (at 0 0 0))
                (property "Datasheet" "" (at 0 0 0))
                (property "Description" "" (at 0 0 0))
                (property "Tolerance" "" (at 0 0 0))
            )
            (symbol "Grandchild"
                (extends "Child")
                (property "Reference" "FB" (at 0 0 0))
                (property "Value" "Grandchild" (at 0 0 0))
                (property "Footprint" "" (at 0 0 0))
                (property "Datasheet" "grandchild.pdf" (at 0 0 0))
                (property "Description" "" (at 0 0 0))
            )
        )"#;

        let lib = KicadSymbolLibrary::from_string(content).unwrap();
        for (name, reference, datasheet) in [
            ("Child", "L", "base.pdf"),
            ("Grandchild", "FB", "grandchild.pdf"),
        ] {
            let symbol = lib.get_symbol_lazy_as_eda(name).unwrap().unwrap();
            assert_eq!(symbol.reference, reference);
            assert_eq!(symbol.footprint, "BaseFootprint");
            assert_eq!(symbol.datasheet.as_deref(), Some(datasheet));
            assert_eq!(symbol.description.as_deref(), Some("Base description"));

            let expected = [
                ("Reference", reference),
                ("Value", name),
                ("Footprint", "Lib:BaseFootprint"),
                ("Datasheet", datasheet),
                ("Description", "Base description"),
                ("Tolerance", ""),
            ]
            .map(|(key, value)| (key.to_string(), value.to_string()));
            assert_eq!(symbol.properties, HashMap::from(expected.clone()));
            let raw = symbol.raw_sexp.as_ref().unwrap();
            assert_eq!(
                pcb_sexpr::kicad::symbol::symbol_properties(raw.as_list().unwrap()),
                BTreeMap::from(expected)
            );
        }

        // The inherited field keeps the parent's placement too.
        let child = lib.get_symbol_lazy("Child").unwrap().unwrap();
        let reference = child.raw_sexp().unwrap().find_list("property").unwrap();
        assert_eq!(reference[1].as_atom(), Some("Reference"));
        assert_eq!(reference[3].as_list().unwrap()[3].as_int(), Some(90));
    }

    #[test]
    fn test_extends_merge_keeps_child_items_in_source_order() {
        let content = r#"(kicad_symbol_lib
            (symbol "Base"
                (pin_numbers (hide yes))
                (in_bom yes)
                (property "Reference" "L" (at 0 0 0))
                (property "Value" "Base" (at 0 0 0))
                (symbol "Base_1_1" (pin passive line (at 0 0 0) (length 2.54) (name "1") (number "1")))
                (embedded_fonts no)
            )
            (symbol "Child"
                (extends "Base")
                (property "Value" "Child" (at 0 0 0))
                (property "Description" "child" (at 0 0 0))
                (property "Manufacturer_Part_Number" "C-1" (at 0 0 0))
                (property "ki_keywords" "child" (at 0 0 0))
                (embedded_fonts no)
            )
        )"#;
        let expected = vec![
            "pin_numbers",
            "in_bom",
            "property:Reference",
            "symbol",
            "property:Value",
            "property:Description",
            "property:Manufacturer_Part_Number",
            "property:ki_keywords",
            "embedded_fonts",
        ];

        // The child's items follow the child's own order, run after run.
        for _ in 0..16 {
            let lib = KicadSymbolLibrary::from_string(content).unwrap();
            let child = lib.get_symbol_lazy("Child").unwrap().unwrap();
            assert_eq!(merged_item_tags(child.raw_sexp.as_ref().unwrap()), expected);
        }
    }

    fn merged_item_tags(sexpr: &Sexpr) -> Vec<String> {
        let SexprKind::List(items) = &sexpr.kind else {
            panic!("symbol is a list");
        };
        items
            .iter()
            .skip(2)
            .filter_map(|item| {
                let SexprKind::List(parts) = &item.kind else {
                    return None;
                };
                let SexprKind::Symbol(tag) = &parts.first()?.kind else {
                    return None;
                };
                if tag != "property" {
                    return Some(tag.clone());
                }
                match &parts.get(1)?.kind {
                    SexprKind::Symbol(name) | SexprKind::String(name) => {
                        Some(format!("property:{name}"))
                    }
                    _ => None,
                }
            })
            .collect()
    }

    #[test]
    fn test_extends_override_pins() {
        let content = r#"(kicad_symbol_lib
            (symbol "Base"
                (symbol "Base_0_1"
                    (pin input line (at 0 0 0) (length 2.54)
                        (name "A" (effects (font (size 1.27 1.27))))
                        (number "1" (effects (font (size 1.27 1.27))))
                    )
                    (pin output line (at 0 0 0) (length 2.54)
                        (name "B" (effects (font (size 1.27 1.27))))
                        (number "2" (effects (font (size 1.27 1.27))))
                    )
                )
            )
            (symbol "Child"
                (extends "Base")
                (symbol "Child_0_1"
                    (pin bidirectional line (at 0 0 0) (length 2.54)
                        (name "X" (effects (font (size 1.27 1.27))))
                        (number "3" (effects (font (size 1.27 1.27))))
                    )
                )
            )
        )"#;

        let lib = KicadSymbolLibrary::from_string(content).unwrap();
        let child = lib.get_symbol_lazy("Child").unwrap().unwrap();

        // Child should have its own pins, not the base pins
        assert_eq!(child.pins.len(), 1);
        assert_eq!(child.pins[0].name, "X");
        assert_eq!(child.pins[0].number, "3");
    }

    #[test]
    fn test_extends_chain() {
        let content = r#"(kicad_symbol_lib
            (symbol "Base"
                (property "PropA" "ValueA" (at 0 0 0))
                (property "PropB" "ValueB" (at 0 0 0))
            )
            (symbol "Middle"
                (extends "Base")
                (property "PropB" "ValueB_Override" (at 0 0 0))
                (property "PropC" "ValueC" (at 0 0 0))
            )
            (symbol "Final"
                (extends "Middle")
                (property "PropC" "ValueC_Override" (at 0 0 0))
                (property "PropD" "ValueD" (at 0 0 0))
            )
        )"#;

        let lib = KicadSymbolLibrary::from_string(content).unwrap();
        let final_symbol = lib.get_symbol_lazy("Final").unwrap().unwrap();

        // Should have properties from entire chain
        assert_eq!(
            final_symbol.properties.get("PropA"),
            Some(&"ValueA".to_string())
        ); // From Base
        assert_eq!(
            final_symbol.properties.get("PropB"),
            Some(&"ValueB_Override".to_string())
        ); // From Middle
        assert_eq!(
            final_symbol.properties.get("PropC"),
            Some(&"ValueC_Override".to_string())
        ); // Overridden in Final
        assert_eq!(
            final_symbol.properties.get("PropD"),
            Some(&"ValueD".to_string())
        ); // New in Final
    }

    #[test]
    fn test_extends_missing_parent() {
        let content = r#"(kicad_symbol_lib
            (symbol "Orphan"
                (extends "MissingParent")
                (property "Value" "OrphanValue" (at 0 0 0))
            )
        )"#;

        let lib = KicadSymbolLibrary::from_string(content).unwrap();
        let orphan = lib.get_symbol_lazy("Orphan").unwrap().unwrap();

        // Should still have its own properties
        assert_eq!(orphan.name(), "Orphan");
        assert_eq!(
            orphan.properties.get("Value"),
            Some(&"OrphanValue".to_string())
        );
    }

    #[test]
    fn test_extends_distributors() {
        let content = r#"(kicad_symbol_lib
            (symbol "Base"
                (property "Mouser Part Number" "123-456" (at 0 0 0))
                (property "Mouser Price/Stock" "https://mouser.com/123-456" (at 0 0 0))
            )
            (symbol "Extended"
                (extends "Base")
                (property "Arrow Part Number" "ARR-789" (at 0 0 0))
                (property "Arrow Price/Stock" "https://arrow.com/arr-789" (at 0 0 0))
                (property "Mouser Part Number" "999-888" (at 0 0 0))
            )
        )"#;

        let lib = KicadSymbolLibrary::from_string(content).unwrap();
        let extended = lib.get_symbol_lazy("Extended").unwrap().unwrap();

        // Should have both distributors
        assert_eq!(extended.distributors.len(), 2);

        // Mouser should be overridden
        let mouser = extended.distributors.get("Mouser").unwrap();
        assert_eq!(mouser.part_number, "999-888");
        assert_eq!(mouser.url, "https://mouser.com/123-456"); // URL inherited

        // Arrow should be new
        let arrow = extended.distributors.get("Arrow").unwrap();
        assert_eq!(arrow.part_number, "ARR-789");
        assert_eq!(arrow.url, "https://arrow.com/arr-789");
    }

    #[test]
    fn test_extends_reference() {
        let content = r#"(kicad_symbol_lib
            (symbol "Base"
                (property "Reference" "J" (at 0 0 0))
            )
            (symbol "Extended"
                (extends "Base")
            )
        )"#;

        let lib = KicadSymbolLibrary::from_string(content).unwrap();
        let extended = lib.get_symbol_lazy("Extended").unwrap().unwrap();
        assert_eq!(extended.reference, "J");
    }

    #[test]
    fn native_stack_groups_follow_effective_pins_through_extends() {
        for (child_pins, stack) in [
            ("", vec!["1", "2"]),
            (
                r#"(pin passive line (name "A") (number "1"))
                (pin passive line (name "B") (number "2"))"#,
                vec![],
            ),
            (
                r#"(pin passive line (name "C") (number "[5,6]"))"#,
                vec!["5", "6"],
            ),
        ] {
            let content = format!(
                r#"(kicad_symbol_lib
                (symbol "Base"
                    (jumper_pin_groups ("3" "4"))
                    (pin passive line (name "P") (number "[1,2]")))
                (symbol "Child" (extends "Base")
                    (jumper_pin_groups ("7" "8"))
                    {child_pins}))"#
            );
            let library = KicadSymbolLibrary::from_string(&content).unwrap();
            let child = library.get_symbol_lazy_as_eda("Child").unwrap().unwrap();
            let mut expected = vec![["3", "4"].into_iter().map(String::from).collect()];
            if !stack.is_empty() {
                expected.push(stack.into_iter().map(String::from).collect());
            }
            expected.sort();
            let mut actual = child.internal_connectivity.groups;
            actual.sort();
            assert_eq!(actual, expected, "{child_pins}");
        }
    }

    #[test]
    fn test_extends_inherits_parent_jumper_metadata() {
        // Matches KiCad's LIB_SYMBOL::Flatten(): jumper metadata on a derived
        // symbol is ignored; the parent's always wins.
        let content = r#"(kicad_symbol_lib
            (symbol "Base"
                (duplicate_pin_numbers_are_jumpers yes)
                (jumper_pin_groups ("1" "2"))
            )
            (symbol "Extended"
                (extends "Base")
                (duplicate_pin_numbers_are_jumpers no)
                (jumper_pin_groups ("5" "6"))
            )
        )"#;

        let lib = KicadSymbolLibrary::from_string(content).unwrap();
        let extended = lib.get_symbol_lazy("Extended").unwrap().unwrap();
        let expected: std::collections::BTreeSet<String> =
            ["1", "2"].into_iter().map(String::from).collect();

        assert!(extended.internal_connectivity.duplicate_numbers_are_jumpers);
        assert_eq!(extended.internal_connectivity.groups, vec![expected]);
    }

    #[test]
    fn test_extends_renames_sub_symbols() {
        let content = r#"(kicad_symbol_lib
            (symbol "BaseIC"
                (property "Reference" "U" (at 0 0 0))
                (symbol "BaseIC_0_1"
                    (rectangle (start -5.08 5.08) (end 5.08 -5.08))
                )
                (symbol "BaseIC_1_1"
                    (pin input line (at -7.62 2.54 0) (length 2.54)
                        (name "IN" (effects (font (size 1.27 1.27))))
                        (number "1" (effects (font (size 1.27 1.27))))
                    )
                )
            )
            (symbol "CustomIC"
                (extends "BaseIC")
                (property "Value" "CustomIC" (at 0 0 0))
            )
        )"#;

        let lib = KicadSymbolLibrary::from_string(content).unwrap();
        let custom = lib.get_symbol_lazy("CustomIC").unwrap().unwrap();

        // Check that the raw S-expression has renamed sub-symbols
        if let Some(raw_sexp) = &custom.raw_sexp {
            let sexp_str = format!("{raw_sexp:?}");

            // Should contain CustomIC_0_1 and CustomIC_1_1, not BaseIC_0_1 and BaseIC_1_1
            assert!(
                sexp_str.contains("CustomIC_0_1"),
                "Should contain CustomIC_0_1"
            );
            assert!(
                sexp_str.contains("CustomIC_1_1"),
                "Should contain CustomIC_1_1"
            );
            assert!(
                !sexp_str.contains("BaseIC_0_1"),
                "Should not contain BaseIC_0_1"
            );
            assert!(
                !sexp_str.contains("BaseIC_1_1"),
                "Should not contain BaseIC_1_1"
            );
        } else {
            panic!("CustomIC should have raw_sexp after extends resolution");
        }
    }
}
