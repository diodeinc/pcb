#![allow(clippy::needless_lifetimes)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock, RwLock};

use allocative::Allocative;
use anyhow::anyhow;
use pcb_eda::kicad::symbol_library::KicadSymbolLibrary;
use starlark::{
    any::ProvidesStaticType,
    collections::SmallMap,
    eval::Evaluator,
    starlark_simple_value,
    values::{
        Absent, Freeze, Heap, NoSerialize, StarlarkValue, Trace, Value, dict::AllocDict,
        list::StarlarkList, starlark_value, tuple::StarlarkTuple,
    },
};
use tracing::instrument;

use crate::lang::evaluator_ext::EvaluatorExt;
use crate::{EvalContext, FileProvider};

/// Global cache for parsed symbol libraries.
static SYMBOL_LIBRARY_CACHE: LazyLock<RwLock<HashMap<String, Arc<KicadSymbolLibrary>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

macro_rules! sym_err {
    ($($arg:tt)*) => {
        starlark::Error::new_other(anyhow!($($arg)*))
    };
}

pub fn invalidate_symbol_library(path: &Path, file_provider: &dyn FileProvider) {
    let canonical = file_provider
        .canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf());
    if let Ok(mut cache) = SYMBOL_LIBRARY_CACHE.write() {
        cache.remove(canonical.to_string_lossy().as_ref());
        cache.remove(path.to_string_lossy().as_ref());
    }
}

/// Symbol represents a schematic symbol definition with pins
#[derive(Clone, Debug, Trace, Allocative, Freeze, PartialEq)]
pub struct SymbolPinAlternate {
    pub name: String,
    pub electrical_type: Option<String>,
    pub graphical_style: Option<String>,
}

#[derive(Clone, Debug, Trace, Allocative, Freeze, PartialEq)]
pub struct SymbolPin {
    pub name: String,
    pub number: String,
    pub electrical_type: Option<String>,
    pub graphical_style: Option<String>,
    pub hidden: bool,
    pub alternates: Vec<SymbolPinAlternate>,
}

#[derive(Clone)]
struct SymbolData {
    name: Option<String>,
    pad_to_signal: SmallMap<String, String>,
    signal_to_pads: Vec<(String, Vec<String>)>,
    signal_pin_types: HashMap<String, Vec<String>>,
    has_no_connect_signals: bool,
    pins: Vec<SymbolPin>,
    source_uri: Option<String>,
    source_format_version: Option<i32>,
    raw_sexp_ast: Option<Arc<pcb_sexpr::Sexpr>>,
    raw_sexp_formatted: OnceLock<Option<String>>,
    is_multi_unit: bool,
    properties: SmallMap<String, String>,
    in_bom: bool,
    internal_connectivity: pcb_sch::InternalConnectivity,
}

impl Default for SymbolData {
    fn default() -> Self {
        Self {
            name: None,
            pad_to_signal: SmallMap::new(),
            signal_to_pads: Vec::new(),
            signal_pin_types: HashMap::new(),
            has_no_connect_signals: false,
            pins: Vec::new(),
            source_uri: None,
            source_format_version: None,
            raw_sexp_ast: None,
            raw_sexp_formatted: OnceLock::new(),
            is_multi_unit: false,
            properties: SmallMap::new(),
            in_bom: true,
            internal_connectivity: pcb_sch::InternalConnectivity::default(),
        }
    }
}

#[derive(Clone, Trace, ProvidesStaticType, NoSerialize, Allocative, Freeze)]
#[repr(C)]
pub struct SymbolValue {
    #[freeze(identity)]
    #[trace(unsafe_ignore)]
    #[allocative(skip)]
    data: Arc<SymbolData>,
}

impl std::fmt::Debug for SymbolValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("Symbol");
        debug.field("name", &self.data.name);
        if let Some(source_uri) = &self.data.source_uri {
            debug.field("source_uri", source_uri);
        }
        if !self.data.pad_to_signal.is_empty() {
            let pins: BTreeMap<&str, &String> = self
                .data
                .pad_to_signal
                .iter()
                .map(|(k, v)| (k.as_str(), v))
                .collect();
            debug.field("pins", &pins);
        }
        if !self.data.properties.is_empty() {
            let props: BTreeMap<&str, &str> = self
                .data
                .properties
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            debug.field("properties", &props);
        }
        debug.finish()
    }
}

starlark_simple_value!(SymbolValue);

#[starlark_value(type = "Symbol")]
impl<'v> StarlarkValue<'v> for SymbolValue {
    #[allow(non_snake_case)]
    #[starlark(constructor)]
    fn Symbol(
        #[starlark(require = pos, default = Absent)] library_spec: Option<Value<'v>>,
        #[starlark(default = Absent)] name: Option<&str>,
        #[starlark(default = Absent)] definition: Option<Value<'v>>,
        #[starlark(default = Absent)] library: Option<&str>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<SymbolValue> {
        let (resolved_library, resolved_name) = match library_spec {
            Some(spec_val) => {
                let spec_str = spec_val
                    .unpack_str()
                    .ok_or_else(|| sym_err!("Positional argument must be a string"))?;
                if let Some((lib_part, name_part)) = spec_str.rsplit_once(':') {
                    if library.is_some() || name.is_some() {
                        return Err(sym_err!(
                            "Cannot specify both positional 'library:name' argument and named 'library' or 'name' parameters"
                        ));
                    }
                    (Some(lib_part.to_owned()), Some(name_part.to_owned()))
                } else {
                    if library.is_some() {
                        return Err(sym_err!(
                            "Cannot specify both positional library argument and named 'library' parameter"
                        ));
                    }
                    (Some(spec_str.to_owned()), name.map(str::to_owned))
                }
            }
            None => (library.map(str::to_owned), name.map(str::to_owned)),
        };

        SymbolValue::from_args(
            resolved_name,
            definition,
            resolved_library,
            eval.eval_context().unwrap(),
        )
    }

    fn get_attr(this: &Self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        (attr == "properties").then(|| {
            heap.alloc(AllocDict(
                this.data
                    .properties
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str())),
            ))
            .to_value()
        })
    }

    fn has_attr(_this: &Self, attr: &str, _heap: Heap<'v>) -> bool {
        attr == "properties"
    }

    fn dir_attr(_this: &Self) -> Vec<String> {
        vec!["properties".to_string()]
    }
}

impl std::fmt::Display for SymbolValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Symbol {{ name: \"{}\", pins: {{",
            self.data.name.as_deref().unwrap_or("<unknown>")
        )?;
        let pins: BTreeMap<&str, &str> = self
            .data
            .pad_to_signal
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        for (i, (pad, sig)) in pins.into_iter().enumerate() {
            if i > 0 {
                write!(f, ",")?;
            }
            write!(f, " \"{pad}\": \"{sig}\"")?;
        }
        write!(f, " }} }}")
    }
}

impl<'v> SymbolValue {
    #[instrument(name = "symbol", skip(definition, eval_ctx), fields(name = name.as_deref().unwrap_or("<anon>"), library = library.as_deref().unwrap_or("<none>")))]
    pub fn from_args(
        name: Option<String>,
        definition: Option<Value<'v>>,
        library: Option<String>,
        eval_ctx: &EvalContext,
    ) -> Result<SymbolValue, starlark::Error> {
        if let Some(def_val) = definition {
            let def_list = StarlarkList::from_value(def_val).ok_or_else(|| {
                sym_err!("`definition` must be a list of (signal_name, [pad_names]) tuples")
            })?;
            let mut pad_to_signal: SmallMap<String, String> = SmallMap::new();
            for item in def_list.values() {
                let tuple = StarlarkTuple::from_value(item).ok_or_else(|| {
                    sym_err!("Each definition item must be a tuple of (signal_name, [pad_names])")
                })?;
                let [sig_val, pads_val] = tuple.content() else {
                    return Err(sym_err!(
                        "Each definition tuple must have exactly 2 elements: (signal_name, [pad_names])"
                    ));
                };
                let signal_name = sig_val
                    .unpack_str()
                    .ok_or_else(|| sym_err!("Signal name must be a string"))?;
                let pad_list = StarlarkList::from_value(*pads_val)
                    .ok_or_else(|| sym_err!("Pad names must be a list"))?;
                if pad_list.is_empty() {
                    return Err(sym_err!(
                        "Pad list for signal '{signal_name}' cannot be empty"
                    ));
                }
                for pad_val in pad_list.values() {
                    let pad_name = pad_val
                        .unpack_str()
                        .ok_or_else(|| sym_err!("Pad name must be a string"))?;
                    if let Some(existing) = pad_to_signal.get(pad_name) {
                        return Err(sym_err!(
                            "Pad '{pad_name}' is already assigned to signal '{existing}'"
                        ));
                    }
                    pad_to_signal.insert(pad_name.to_owned(), signal_name.to_owned());
                }
            }
            let pins = symbol_pins_from_pad_map(&pad_to_signal);
            return Ok(SymbolValue::from_data(SymbolData {
                name: Some(name.unwrap_or_else(|| "Symbol".to_owned())),
                pad_to_signal,
                pins,
                ..Default::default()
            }));
        }

        let Some(library_path) = library else {
            return Err(sym_err!(
                "Symbol requires either 'definition' or 'library' parameter"
            ));
        };
        let current_file = eval_ctx
            .source_path()
            .ok_or_else(|| sym_err!("No source path available"))?;
        let direct_key = (
            eval_ctx.get_config().active_root_package.clone(),
            PathBuf::from(&current_file),
            library_path.clone(),
            name.clone(),
        );
        if let Some(cached) = eval_ctx.caches().direct_symbol_cache.get(&direct_key) {
            return Ok(cached);
        }
        let resolved_path =
            resolve_symbol_library_path(&library_path, eval_ctx, Path::new(&current_file))?;
        let canonical_path = eval_ctx.canonical_path(&resolved_path);

        let slot = eval_ctx
            .caches()
            .symbol_cache
            .slot((canonical_path, name.clone()));
        let result = slot.get_or_init(|| {
            Self::load_library_symbol(&resolved_path, name, eval_ctx).map_err(|e| e.to_string())
        });
        match result {
            Ok(sym) => {
                eval_ctx
                    .caches()
                    .direct_symbol_cache
                    .insert(direct_key, sym.clone());
                Ok(sym.clone())
            }
            Err(msg) => Err(sym_err!("{msg}")),
        }
    }

    fn load_library_symbol(
        resolved_path: &Path,
        name: Option<String>,
        eval_ctx: &EvalContext,
    ) -> starlark::Result<SymbolValue> {
        let file_provider = eval_ctx.file_provider();
        let (symbol, source_path, source_format_version) =
            if file_provider.is_directory(resolved_path) {
                load_split_library_symbol(resolved_path, name, file_provider)?
            } else {
                let library = get_or_load_library(resolved_path, file_provider)?;
                let available = library.symbol_names();
                let symbol_name = select_symbol_name(resolved_path, name, &available)?;
                let symbol = parse_library_symbol(&library, &symbol_name, None)?;
                (
                    symbol,
                    resolved_path.to_path_buf(),
                    library.format_version(),
                )
            };

        let source_uri = eval_ctx
            .resolution()
            .format_package_uri(&source_path)
            .ok_or_else(|| {
                sym_err!(
                    "Symbol library '{}' must resolve inside a workspace or dependency package",
                    source_path.display()
                )
            })?;
        let properties = symbol
            .properties
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        Ok(SymbolValue::from_eda_symbol(
            symbol,
            Some(source_uri),
            source_format_version,
            properties,
        ))
    }

    fn from_data(mut data: SymbolData) -> Self {
        let mut grouped: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for (pad_number, signal_val) in data.pad_to_signal.iter() {
            grouped
                .entry(signal_val.as_str())
                .or_default()
                .push(pad_number.clone());
        }
        data.signal_to_pads = grouped
            .into_iter()
            .map(|(sig, pads)| (sig.to_owned(), pads))
            .collect();
        let mut pin_types_by_signal: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        for pin in &data.pins {
            let Some(sig) = data.pad_to_signal.get(&pin.number) else {
                continue;
            };
            let entry = pin_types_by_signal.entry(sig.as_str()).or_default();
            if let Some(t) = pin.electrical_type.as_deref() {
                entry.insert(t);
            }
            for alt in &pin.alternates {
                if let Some(t) = alt.electrical_type.as_deref() {
                    entry.insert(t);
                }
            }
        }
        data.has_no_connect_signals = false;
        data.signal_pin_types = pin_types_by_signal
            .into_iter()
            .filter(|(_, types)| !types.is_empty())
            .map(|(sig, types)| {
                if types.len() == 1 && types.contains("no_connect") {
                    data.has_no_connect_signals = true;
                }
                (
                    sig.to_owned(),
                    types.into_iter().map(str::to_owned).collect(),
                )
            })
            .collect();
        Self {
            data: Arc::new(data),
        }
    }

    pub(crate) fn from_pad_map(pad_to_signal: SmallMap<String, String>) -> Self {
        let pins = symbol_pins_from_pad_map(&pad_to_signal);
        Self::from_data(SymbolData {
            pad_to_signal,
            pins,
            ..Default::default()
        })
    }

    pub(crate) fn with_pad_to_signal(&self, pad_to_signal: SmallMap<String, String>) -> Self {
        let mut data = (*self.data).clone();
        data.pad_to_signal = pad_to_signal;
        Self::from_data(data)
    }

    pub fn name(&self) -> Option<&str> {
        self.data.name.as_deref()
    }
    pub fn pad_to_signal(&self) -> &SmallMap<String, String> {
        &self.data.pad_to_signal
    }
    pub fn signal_to_pads(&self) -> &[(String, Vec<String>)] {
        &self.data.signal_to_pads
    }
    pub fn has_signal(&self, name: &str) -> bool {
        self.data
            .signal_to_pads
            .binary_search_by(|(s, _)| s.as_str().cmp(name))
            .is_ok()
    }
    pub fn signal_pin_types(&self, signal_name: &str) -> &[String] {
        self.data
            .signal_pin_types
            .get(signal_name)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
    pub fn is_signal_only_no_connect(&self, signal_name: &str) -> bool {
        matches!(self.signal_pin_types(signal_name), [pt] if pt == "no_connect")
    }
    pub fn has_no_connect_signals(&self) -> bool {
        self.data.has_no_connect_signals
    }
    pub fn pins(&self) -> &[SymbolPin] {
        &self.data.pins
    }
    pub fn source_uri(&self) -> Option<&str> {
        self.data.source_uri.as_deref()
    }
    pub fn raw_sexp(&self) -> Option<&str> {
        self.data
            .raw_sexp_formatted
            .get_or_init(|| {
                self.data.raw_sexp_ast.as_ref().map(|s| {
                    pcb_sexpr::formatter::format_tree(s, pcb_sexpr::formatter::FormatMode::Normal)
                })
            })
            .as_deref()
    }

    pub fn is_multi_unit(&self) -> bool {
        self.data.is_multi_unit
    }
    pub fn source_format_version(&self) -> Option<i32> {
        self.data.source_format_version
    }
    pub fn signal_names(&self) -> impl Iterator<Item = &str> {
        self.data.pad_to_signal.values().map(String::as_str)
    }
    pub fn properties(&self) -> &SmallMap<String, String> {
        &self.data.properties
    }
    pub fn in_bom(&self) -> bool {
        self.data.in_bom
    }
    pub fn internal_connectivity(&self) -> &pcb_sch::InternalConnectivity {
        &self.data.internal_connectivity
    }

    pub fn explicit_jumper_signal_groups(&self) -> Vec<Vec<&str>> {
        self.data
            .internal_connectivity
            .groups
            .iter()
            .filter_map(|group| {
                let mut seen = HashSet::new();
                let signals: Vec<&str> = group
                    .iter()
                    .filter_map(|n| self.data.pad_to_signal.get(n).map(String::as_str))
                    .filter(|sig| seen.insert(*sig))
                    .collect();
                (signals.len() >= 2).then_some(signals)
            })
            .collect()
    }

    fn from_eda_symbol(
        symbol: pcb_eda::Symbol,
        source_uri: Option<String>,
        source_format_version: Option<i32>,
        properties: SmallMap<String, String>,
    ) -> Self {
        let mut pad_to_signal: SmallMap<String, String> = SmallMap::new();
        let pins = symbol
            .pins
            .iter()
            .map(|pin| {
                // First occurrence wins for repeated pin numbers.
                if !pad_to_signal.contains_key(&pin.number) {
                    pad_to_signal.insert(pin.number.clone(), pin.signal_name().to_owned());
                }
                SymbolPin {
                    name: pin.name.clone(),
                    number: pin.number.clone(),
                    electrical_type: pin.electrical_type.clone(),
                    graphical_style: pin.graphical_style.clone(),
                    hidden: pin.hidden,
                    alternates: pin
                        .alternates
                        .iter()
                        .map(|alt| SymbolPinAlternate {
                            name: alt.name.clone(),
                            electrical_type: alt.electrical_type.clone(),
                            graphical_style: alt.graphical_style.clone(),
                        })
                        .collect(),
                }
            })
            .collect();

        let is_multi_unit = symbol.raw_sexp.as_deref().is_some_and(is_multi_unit_sexp);
        Self::from_data(SymbolData {
            name: Some(symbol.name),
            pad_to_signal,
            pins,
            source_uri,
            source_format_version,
            raw_sexp_ast: symbol.raw_sexp,
            is_multi_unit,
            properties,
            in_bom: symbol.in_bom,
            internal_connectivity: pcb_sch::InternalConnectivity::new(
                symbol.internal_connectivity.duplicate_numbers_are_jumpers,
                symbol.internal_connectivity.groups,
            ),
            ..Default::default()
        })
    }
}

fn is_multi_unit_sexp(sexp: &pcb_sexpr::Sexpr) -> bool {
    let Some(items) = sexp.as_list() else {
        return false;
    };
    items.iter().skip(1).any(|child| {
        let Some(list) = child.as_list() else {
            return false;
        };
        list.first().and_then(|s| s.as_sym()) == Some("symbol")
            && list.get(1).and_then(|s| s.as_atom()).is_some_and(|name| {
                let mut parts = name.rsplitn(3, '_');
                let _style = parts.next();
                parts
                    .next()
                    .and_then(|u| u.parse::<u32>().ok())
                    .is_none_or(|unit| unit > 1)
            })
    })
}

pub(crate) fn symbol_pins_from_pad_map(pad_to_signal: &SmallMap<String, String>) -> Vec<SymbolPin> {
    pad_to_signal
        .iter()
        .map(|(pad, signal)| SymbolPin {
            name: signal.clone(),
            number: pad.clone(),
            electrical_type: None,
            graphical_style: None,
            hidden: false,
            alternates: Vec::new(),
        })
        .collect()
}

fn select_symbol_name<S: AsRef<str>>(
    library_path: &Path,
    requested: Option<String>,
    available: &[S],
) -> starlark::Result<String> {
    let join_available = || {
        available
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<_>>()
            .join(", ")
    };
    if let Some(name) = requested {
        if available.iter().any(|c| c.as_ref() == name) {
            Ok(name)
        } else {
            Err(sym_err!(
                "Symbol '{name}' not found in library '{}'. Available symbols: {}",
                library_path.display(),
                join_available()
            ))
        }
    } else {
        match available {
            [only] => Ok(only.as_ref().to_owned()),
            [] => Err(sym_err!(
                "No symbols found in library '{}'",
                library_path.display()
            )),
            _ => Err(sym_err!(
                "Library '{}' contains {} symbols. Please specify which one with the 'name' parameter. Available symbols: {}",
                library_path.display(),
                available.len(),
                join_available()
            )),
        }
    }
}

fn parse_library_symbol(
    library: &KicadSymbolLibrary,
    symbol_name: &str,
    dir: Option<&Path>,
) -> starlark::Result<pcb_eda::Symbol> {
    library
        .get_symbol_lazy_as_eda(symbol_name)
        .map_err(|e| sym_err!("Failed to parse symbol '{symbol_name}': {e}"))?
        .ok_or_else(|| match dir {
            Some(d) => sym_err!(
                "Symbol '{symbol_name}' not found in library '{}'",
                d.display()
            ),
            None => sym_err!("Symbol '{symbol_name}' not found in library"),
        })
}

/// Get a library from cache, or load it lazily (scanning names and byte ranges only).
#[instrument(name = "load_library", skip(file_provider), fields(path = %path.display()))]
pub(crate) fn get_or_load_library(
    path: &Path,
    file_provider: &dyn FileProvider,
) -> starlark::Result<Arc<KicadSymbolLibrary>> {
    let cache_key = file_provider
        .canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();

    if let Some(library) = SYMBOL_LIBRARY_CACHE
        .read()
        .map_err(|e| sym_err!("Failed to lock cache: {e}"))?
        .get(&cache_key)
    {
        return Ok(Arc::clone(library));
    }

    let contents = file_provider
        .read_file(path)
        .map_err(|e| sym_err!("Failed to read symbol library '{}': {e}", path.display()))?;
    let library = Arc::new(
        KicadSymbolLibrary::from_string(contents)
            .map_err(|e| sym_err!("Failed to parse symbol library {}: {e}", path.display()))?,
    );
    SYMBOL_LIBRARY_CACHE
        .write()
        .map_err(|e| sym_err!("Failed to lock cache: {e}"))?
        .insert(cache_key, Arc::clone(&library));
    Ok(library)
}

fn resolve_symbol_library_path(
    library_path: &str,
    eval_ctx: &EvalContext,
    current_file: &Path,
) -> starlark::Result<PathBuf> {
    eval_ctx
        .resolve_path_cached(library_path, current_file)
        .or_else(|err| {
            library_path
                .strip_suffix(".kicad_sym")
                .and_then(|stem| {
                    eval_ctx
                        .resolve_path_cached(&format!("{stem}.kicad_symdir"), current_file)
                        .ok()
                })
                .filter(|p| {
                    let fp = eval_ctx.file_provider();
                    fp.exists(p) || fp.is_directory(p)
                })
                .ok_or_else(|| sym_err!("Failed to resolve library path: {err}"))
        })
}

fn collect_split_library_sources(
    dir: &Path,
    symbol_name: &str,
    file_provider: &dyn FileProvider,
    seen: &mut HashSet<String>,
    sources: &mut Vec<(PathBuf, String)>,
) -> starlark::Result<()> {
    if !seen.insert(symbol_name.to_string()) {
        return Ok(());
    }
    let symbol_path = dir.join(format!("{symbol_name}.kicad_sym"));
    let contents = file_provider.read_file(&symbol_path).map_err(|e| {
        sym_err!(
            "Failed to read symbol library '{}': {e}",
            symbol_path.display()
        )
    })?;
    if contents.contains("(extends ") {
        let library = KicadSymbolLibrary::from_string(contents.clone()).map_err(|e| {
            sym_err!(
                "Failed to parse symbol library {}: {e}",
                symbol_path.display()
            )
        })?;
        let symbol = library
            .get_symbol_lazy(symbol_name)
            .map_err(|e| sym_err!("Failed to parse symbol '{symbol_name}': {e}"))?
            .ok_or_else(|| {
                sym_err!(
                    "Symbol '{symbol_name}' not found in library '{}'",
                    symbol_path.display()
                )
            })?;
        if let Some(parent_name) = symbol.extends() {
            collect_split_library_sources(dir, parent_name, file_provider, seen, sources)?;
        }
    }
    sources.push((symbol_path, contents));
    Ok(())
}

fn split_library(
    dir: &Path,
    symbol_name: &str,
    file_provider: &dyn FileProvider,
) -> starlark::Result<(Arc<KicadSymbolLibrary>, Vec<PathBuf>)> {
    let symbol_path = dir.join(format!("{symbol_name}.kicad_sym"));
    if let Ok(library) = get_or_load_library(&symbol_path, file_provider)
        && library
            .sources()
            .first()
            .is_some_and(|s| !s.contains("(extends "))
    {
        return Ok((library, vec![symbol_path]));
    }
    let (mut sources, mut seen) = (Vec::new(), HashSet::new());
    collect_split_library_sources(dir, symbol_name, file_provider, &mut seen, &mut sources)?;
    let (paths, contents): (Vec<_>, Vec<_>) = sources.into_iter().unzip();
    let library = KicadSymbolLibrary::from_sources(contents)
        .map_err(|e| sym_err!("Failed to parse symbol library {}: {e}", dir.display()))?;
    Ok((Arc::new(library), paths))
}

/// The library that symbol `name` in file `path` was loaded from, with its backing source files.
pub(crate) fn loaded_symbol_library(
    path: &Path,
    name: &str,
    file_provider: &dyn FileProvider,
) -> starlark::Result<(Arc<KicadSymbolLibrary>, Vec<PathBuf>)> {
    if let Some(dir) = path
        .parent()
        .filter(|d| d.extension().is_some_and(|e| e == "kicad_symdir"))
    {
        split_library(dir, name, file_provider)
    } else {
        Ok((
            get_or_load_library(path, file_provider)?,
            vec![path.to_path_buf()],
        ))
    }
}

fn load_split_library_symbol(
    dir: &Path,
    requested_name: Option<String>,
    file_provider: &dyn FileProvider,
) -> starlark::Result<(pcb_eda::Symbol, PathBuf, Option<i32>)> {
    let symbol_name = match requested_name {
        Some(name) if file_provider.exists(&dir.join(format!("{name}.kicad_sym"))) => name,
        other => {
            let mut entries = file_provider
                .list_directory(dir)
                .map_err(|e| sym_err!("Failed to list symbol library '{}': {e}", dir.display()))?;
            entries.sort();
            let available: Vec<String> = entries
                .into_iter()
                .filter(|e| e.extension().and_then(|x| x.to_str()) == Some("kicad_sym"))
                .filter_map(|e| e.file_stem()?.to_str().map(str::to_owned))
                .collect();
            select_symbol_name(dir, other, &available)?
        }
    };
    let (library, _) = split_library(dir, &symbol_name, file_provider)?;
    let symbol = parse_library_symbol(&library, &symbol_name, Some(dir))?;
    Ok((
        symbol,
        dir.join(format!("{symbol_name}.kicad_sym")),
        library.format_version(),
    ))
}

#[cfg(test)]
impl SymbolValue {
    pub(crate) fn with_properties(properties: SmallMap<String, String>) -> Self {
        Self::from_data(SymbolData {
            name: Some("Test".to_string()),
            properties,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_pin_metadata() {
        let symbol = pcb_eda::Symbol::from_string(
            r#"(kicad_symbol_lib
  (version 20211014)
  (generator "test")
  (symbol "AlternatePinDemo"
    (property "Reference" "U")
    (symbol "AlternatePinDemo_0_1"
      (pin bidirectional line
        (at 1.27 2.54 180)
        (length 2.54)
        (name "PIO1")
        (number "1")
        (alternate "GPIO1" bidirectional line)
        (alternate "nRESET" input inverted)
      )
    )
  )
)"#,
            "kicad_sym",
        )
        .expect("symbol should parse");

        let mut properties = SmallMap::new();
        properties.insert("Reference".to_string(), "U".to_string());

        let symbol_value = SymbolValue::from_eda_symbol(
            symbol,
            Some("package://demo/AlternatePinDemo.kicad_sym".to_string()),
            Some(20211014),
            properties,
        );

        assert_eq!(
            symbol_value.pad_to_signal().get("1").map(String::as_str),
            Some("PIO1")
        );
        assert_eq!(symbol_value.pins().len(), 1);

        let pin = &symbol_value.pins()[0];
        assert_eq!(pin.name, "PIO1");
        assert_eq!(pin.number, "1");
        assert_eq!(pin.electrical_type.as_deref(), Some("bidirectional"));
        assert_eq!(pin.graphical_style.as_deref(), Some("line"));
        assert_eq!(pin.alternates.len(), 2);
        assert_eq!(pin.alternates[0].name, "GPIO1");
        assert_eq!(
            pin.alternates[0].electrical_type.as_deref(),
            Some("bidirectional")
        );
        assert_eq!(pin.alternates[1].name, "nRESET");
        assert_eq!(pin.alternates[1].electrical_type.as_deref(), Some("input"));
        assert_eq!(
            pin.alternates[1].graphical_style.as_deref(),
            Some("inverted")
        );
    }

    #[test]
    fn duplicate_pin_numbers_collapse_to_first_signal() {
        let symbol = pcb_eda::Symbol::from_string(
            r#"(kicad_symbol_lib
  (version 20251024)
  (generator "test")
  (symbol "DuplicatePins"
    (duplicate_pin_numbers_are_jumpers yes)
    (symbol "DuplicatePins_1_1"
      (pin passive line (at 0 0 0) (length 2.54) (name "A") (number "1"))
      (pin passive line (at 0 0 0) (length 2.54) (name "B") (number "1"))
    )
  )
)"#,
            "kicad_sym",
        )
        .expect("symbol should parse");

        let symbol_value = SymbolValue::from_eda_symbol(symbol, None, None, SmallMap::new());

        assert_eq!(
            symbol_value.pad_to_signal().get("1").map(String::as_str),
            Some("A")
        );
        assert_eq!(symbol_value.pins().len(), 2);
        assert_eq!(symbol_value.pins()[0].name, "A");
        assert_eq!(symbol_value.pins()[1].name, "B");
        assert!(
            symbol_value
                .internal_connectivity()
                .duplicate_numbers_are_jumpers
        );
    }

    #[test]
    fn explicit_jumper_groups_map_to_public_signals() {
        let symbol = pcb_eda::Symbol::from_string(
            r#"(kicad_symbol_lib
  (version 20251024)
  (generator "test")
  (symbol "ExplicitJumpers"
    (jumper_pin_groups ("1" "3") ("3" "99"))
    (symbol "ExplicitJumpers_1_1"
      (pin passive line (at 0 0 0) (length 2.54) (name "A") (number "1"))
      (pin passive line (at 0 0 0) (length 2.54) (name "B") (number "3"))
    )
  )
)"#,
            "kicad_sym",
        )
        .expect("symbol should parse");

        let symbol_value = SymbolValue::from_eda_symbol(symbol, None, None, SmallMap::new());

        assert_eq!(
            symbol_value.explicit_jumper_signal_groups(),
            vec![vec!["A", "B"]]
        );
    }
}
