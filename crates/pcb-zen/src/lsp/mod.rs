pub mod signature;

use log::{debug, info};
use lsp_server::ResponseError;
use lsp_types::{
    DiagnosticRelatedInformation, DiagnosticSeverity, Hover, HoverContents, Location,
    MarkupContent, MarkupKind, Position as LspPosition, Range as LspRange, ServerCapabilities,
    SignatureHelpOptions, WorkDoneProgressOptions,
};
use pcb_sch::position::{Position, edit_position_comments, symbol_id_to_comment_key};
use pcb_starlark_lsp::server::{
    self, CompletionMeta, LspContext, LspEvalResult, LspUri, Response, StringLiteralResult,
};
use pcb_zen_core::config::find_workspace_root;
use pcb_zen_core::file_extensions::is_kicad_symbol_file;
use pcb_zen_core::lang::module::ModuleLoader;
use pcb_zen_core::lang::symbol::invalidate_symbol_library;
use pcb_zen_core::lang::type_info::ParameterInfo;
use pcb_zen_core::resolution::ResolutionResult;
use pcb_zen_core::{
    DefaultFileProvider, EvalContext, EvalContextConfig, FileProvider, FileProviderError,
    SymbolInfo, SymbolKind,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use starlark::docs::DocModule;
use starlark::errors::EvalSeverity;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use url::Url;

const INVALID_PARAMS: i32 = -32602;
const INTERNAL_ERROR: i32 = -32603;
const CONTENT_MODIFIED: i32 = -32801;

/// Save-time simulation runs inside `didSave` and blocks the language server until ngspice exits.
const SIM_ON_SAVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

fn content_hash(content: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(content.as_bytes()))
}

fn offset_to_lsp_position(content: &str, offset: usize) -> LspPosition {
    let prefix = &content[..offset];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() as u32;
    let line_start = prefix.rfind('\n').map_or(0, |i| i + 1);
    let character = prefix[line_start..]
        .chars()
        .map(|c| c.len_utf16() as u32)
        .sum();
    LspPosition::new(line, character)
}

fn span_to_range(span: &starlark::codemap::ResolvedSpan) -> LspRange {
    LspRange::new(
        LspPosition::new(span.begin.line as u32, span.begin.column as u32),
        LspPosition::new(span.end.line as u32, span.end.column as u32),
    )
}

fn starlark_uri(symbol: &str) -> Option<LspUri> {
    Url::parse(&format!("starlark:/{symbol}.zen"))
        .ok()
        .and_then(|u| LspUri::try_from(u).ok())
}

fn is_zen_source(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("zen" | "star")
    )
}

fn rpc_err(code: i32, message: impl Into<String>) -> ResponseError {
    ResponseError {
        code,
        message: message.into(),
        data: None,
    }
}

/// Language-server state, containing only owned results of evaluations.
pub struct LspEvalContext {
    eager: bool,
    analysis: RwLock<HashMap<PathBuf, FileAnalysis>>,
    builtin_docs: HashMap<LspUri, String>,
    builtin_meta: HashMap<String, SymbolInfo>,
    file_provider: Arc<dyn FileProvider>,
    offline: bool,
    resolution_cache: RwLock<HashMap<PathBuf, Arc<ResolutionResult>>>,
    workspace_root_cache: RwLock<HashMap<PathBuf, PathBuf>>,
    open_files: Arc<RwLock<HashMap<PathBuf, String>>>,
    netlist_subscriptions: Arc<RwLock<HashMap<PathBuf, HashMap<String, JsonValue>>>>,
    last_schematics: Arc<RwLock<HashMap<PathBuf, pcb_sch::Schematic>>>,
    custom_request_handler: Option<Arc<CustomRequestHandler>>,
}

type CustomRequestHandler =
    dyn Fn(&str, &JsonValue) -> anyhow::Result<Option<JsonValue>> + Send + Sync;

#[derive(Default)]
struct FileAnalysis {
    symbols: HashMap<String, SymbolInfo>,
    dependencies: HashSet<PathBuf>,
}

struct OverlayFileProvider {
    base: Arc<dyn FileProvider>,
    open_files: Arc<RwLock<HashMap<PathBuf, String>>>,
}

impl OverlayFileProvider {
    fn overlay<T>(&self, path: &Path, f: impl FnOnce(&String) -> T) -> Option<T> {
        let open_files = self.open_files.read().unwrap();
        // Workspace discovery reads every manifest before anything is open;
        // an empty overlay must not cost a canonicalize per path.
        if open_files.is_empty() {
            return None;
        }
        open_files
            .get(path)
            .or_else(|| open_files.get(&self.base.canonicalize(path).ok()?))
            .map(f)
    }
}

impl FileProvider for OverlayFileProvider {
    fn read_file(&self, path: &Path) -> Result<String, FileProviderError> {
        self.overlay(path, String::clone)
            .map_or_else(|| self.base.read_file(path), Ok)
    }
    fn exists(&self, path: &Path) -> bool {
        self.overlay(path, |_| ()).is_some() || self.base.exists(path)
    }
    fn is_directory(&self, path: &Path) -> bool {
        self.base.is_directory(path)
    }
    fn is_symlink(&self, path: &Path) -> bool {
        self.base.is_symlink(path)
    }
    fn list_directory(&self, path: &Path) -> Result<Vec<PathBuf>, FileProviderError> {
        self.base.list_directory(path)
    }
    fn list_directory_entries(
        &self,
        path: &Path,
    ) -> Result<Vec<pcb_zen_core::DirEntry>, FileProviderError> {
        self.base.list_directory_entries(path)
    }
    fn canonicalize(&self, path: &Path) -> Result<PathBuf, FileProviderError> {
        self.base.canonicalize(path)
    }
    fn cache_dir(&self) -> PathBuf {
        self.base.cache_dir()
    }
}

impl Default for LspEvalContext {
    fn default() -> Self {
        use starlark::environment::LibraryExtension as Ext;
        let globals = starlark::environment::GlobalsBuilder::extended_by(&[
            Ext::RecordType,
            Ext::EnumType,
            Ext::Typing,
            Ext::StructType,
            Ext::Print,
            Ext::Debug,
            Ext::Partial,
            Ext::Breakpoint,
            Ext::SetType,
            Ext::Json,
        ])
        .build();

        let builtin_docs = globals
            .documentation()
            .members
            .into_iter()
            .filter_map(|(name, item)| Some((starlark_uri(&name)?, item.render_as_code(&name))))
            .collect();

        let open_files = Arc::new(RwLock::new(HashMap::new()));
        let file_provider: Arc<dyn FileProvider> = Arc::new(OverlayFileProvider {
            base: Arc::new(DefaultFileProvider::new()),
            open_files: open_files.clone(),
        });
        let builtin_meta = EvalContext::build_globals()
            .documentation()
            .members
            .into_iter()
            .map(|(name, item)| {
                let info = SymbolInfo {
                    kind: SymbolKind::Function,
                    parameters: None,
                    source_path: None,
                    type_name: "function".to_string(),
                    documentation: Some(item.render_as_code(&name)),
                };
                (name, info)
            })
            .collect();

        Self {
            eager: true,
            analysis: Default::default(),
            builtin_docs,
            builtin_meta,
            file_provider,
            offline: false,
            resolution_cache: Default::default(),
            workspace_root_cache: Default::default(),
            open_files,
            netlist_subscriptions: Default::default(),
            last_schematics: Default::default(),
            custom_request_handler: None,
        }
    }
}

impl LspEvalContext {
    pub fn set_offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    pub fn set_eager(mut self, eager: bool) -> Self {
        self.eager = eager;
        self
    }

    pub fn with_custom_request_handler<F>(mut self, handler: F) -> Self
    where
        F: Fn(&str, &JsonValue) -> anyhow::Result<Option<JsonValue>> + Send + Sync + 'static,
    {
        self.custom_request_handler = Some(Arc::new(handler));
        self
    }

    fn diagnostic_target_uri(path: &str) -> Option<lsp_types::Uri> {
        (!path.is_empty())
            .then(|| {
                Url::from_file_path(path)
                    .ok()
                    .or_else(|| Url::parse(path).ok())
            })
            .flatten()
            .and_then(|url| server::url_to_uri(&url))
    }

    fn open_file_contents(&self, path: &Path) -> Option<String> {
        let open = self.open_files.read().unwrap();
        open.get(path)
            .or_else(|| open.get(&self.file_provider.canonicalize(path).ok()?))
            .cloned()
    }

    fn store_open_file(&self, path: &Path, contents: &str) {
        let mut open = self.open_files.write().unwrap();
        let owned = contents.to_string();
        open.insert(path.to_path_buf(), owned.clone());
        if let Ok(canon) = self.file_provider.canonicalize(path) {
            open.insert(canon, owned);
        }
    }

    fn remove_open_file(&self, path: &Path) {
        let mut open = self.open_files.write().unwrap();
        open.remove(path);
        if let Ok(canon) = self.file_provider.canonicalize(path) {
            open.remove(&canon);
        }
    }

    fn maybe_invalidate_symbol_library(&self, path: &Path) -> bool {
        let is_sym = is_kicad_symbol_file(path.extension());
        if is_sym {
            invalidate_symbol_library(path, self.file_provider.as_ref());
        }
        is_sym
    }

    fn maybe_invalidate_resolution_cache(&self, path: &Path) -> bool {
        let is_manifest = path.file_name().and_then(|n| n.to_str()) == Some("pcb.toml");
        if is_manifest {
            self.resolution_cache.write().unwrap().clear();
            self.workspace_root_cache.write().unwrap().clear();
        }
        is_manifest
    }

    fn normalize_path(&self, path: &Path) -> PathBuf {
        self.file_provider
            .canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
    }

    fn set_netlist_subscription(&self, path: &Path, inputs: &HashMap<String, JsonValue>) {
        self.netlist_subscriptions
            .write()
            .unwrap()
            .insert(self.normalize_path(path), inputs.clone());
    }

    fn get_netlist_inputs(&self, path: &Path) -> Option<HashMap<String, JsonValue>> {
        self.netlist_subscriptions
            .read()
            .unwrap()
            .get(&self.normalize_path(path))
            .cloned()
    }

    fn get_last_schematic(&self, path: &Path) -> Option<pcb_sch::Schematic> {
        self.last_schematics
            .read()
            .unwrap()
            .get(&self.normalize_path(path))
            .cloned()
    }

    fn evaluate_with_inputs(
        &self,
        path: &Path,
        inputs: &HashMap<String, JsonValue>,
    ) -> ZenerEvaluateResponse {
        let maybe_contents = self
            .get_load_contents(&LspUri::File(path.to_path_buf()))
            .ok()
            .flatten();
        let evaluated_content_hash = maybe_contents.as_deref().map(content_hash);
        let mut ctx =
            EvalContext::from_caches_and_config(Default::default(), self.config_for(path));
        if let Some(contents) = maybe_contents {
            ctx = ctx.set_source_contents(contents);
        }
        if !inputs.is_empty() {
            ctx.set_json_inputs(starlark::collections::SmallMap::from_iter(inputs.clone()));
        }

        let eval_result = ctx.eval();
        let parameters = eval_result.output.as_ref().map(|o| o.signature.clone());
        let schematic_result = eval_result.and_then(|o| o.to_schematic_with_diagnostics());
        Self::evaluation_response(parameters, schematic_result, evaluated_content_hash)
    }

    fn evaluation_response(
        parameters: Option<Vec<ParameterInfo>>,
        schematic_result: pcb_zen_core::WithDiagnostics<pcb_sch::Schematic>,
        content_hash: Option<String>,
    ) -> ZenerEvaluateResponse {
        ZenerEvaluateResponse {
            success: schematic_result.is_success(),
            parameters,
            // Return the schematic even with error diagnostics so viewers can still render it.
            schematic: schematic_result
                .output
                .as_ref()
                .and_then(|s| serde_json::to_value(s).ok()),
            diagnostics: schematic_result
                .diagnostics
                .into_iter()
                .map(|d| diagnostic_to_info(&d))
                .collect(),
            content_hash,
        }
    }

    fn workspace_root_for(&self, file_path: &Path) -> PathBuf {
        let start_dir = if self.file_provider.is_directory(file_path) {
            file_path.to_path_buf()
        } else {
            file_path.parent().unwrap_or(file_path).to_path_buf()
        };
        if let Some(root) = self.workspace_root_cache.read().unwrap().get(&start_dir) {
            return root.clone();
        }
        let workspace_root = find_workspace_root(self.file_provider.as_ref(), file_path)
            .expect("failed to find workspace root");
        self.workspace_root_cache
            .write()
            .unwrap()
            .insert(start_dir, workspace_root.clone());
        workspace_root
    }

    fn resolution_for(&self, file_path: &Path) -> Arc<ResolutionResult> {
        let workspace_root = self.workspace_root_for(file_path);
        if let Some(cached) = self.resolution_cache.read().unwrap().get(&workspace_root) {
            return cached.clone();
        }
        let resolution = match crate::get_workspace_info(&self.file_provider, &workspace_root)
            .and_then(|ws| crate::resolve_workspace_dependencies(ws, &workspace_root, self.offline))
        {
            Ok(resolution) => Arc::new(resolution),
            Err(err) => {
                debug!(
                    "Failed to resolve dependencies for {}: {err:#}",
                    workspace_root.display()
                );
                return Arc::new(ResolutionResult::empty());
            }
        };
        self.resolution_cache
            .write()
            .unwrap()
            .insert(workspace_root, resolution.clone());
        resolution
    }

    fn config_for(&self, file_path: &Path) -> EvalContextConfig {
        EvalContextConfig::new(self.file_provider.clone(), self.resolution_for(file_path))
            .set_source_path(file_path.to_path_buf())
    }

    fn analyze_module(
        &self,
        path: &Path,
        module: &starlark::environment::FrozenModule,
        config: &EvalContextConfig,
    ) -> FileAnalysis {
        let mut analysis = FileAnalysis::default();
        for name in module.names() {
            let Ok(Some(owned)) = module.get_option_ref(name) else {
                continue;
            };
            let value = owned.value();
            let info = if let Some(loader) = value.downcast_ref::<ModuleLoader>() {
                let mut target = PathBuf::from(&loader.source_path);
                if target.is_relative()
                    && let Some(parent) = path.parent()
                {
                    target = parent.join(target);
                }
                let target = self.normalize_path(&target);
                analysis.dependencies.insert(target.clone());
                SymbolInfo {
                    kind: SymbolKind::Module,
                    parameters: Some(loader.params()),
                    source_path: Some(target),
                    type_name: "ModuleLoader".to_string(),
                    documentation: None,
                }
            } else {
                let typ = value.get_type();
                SymbolInfo {
                    kind: match typ {
                        "NativeFunction" | "function" | "FrozenNativeFunction" => {
                            SymbolKind::Function
                        }
                        "ComponentFactory" | "ComponentType" => SymbolKind::Component,
                        "InterfaceFactory" => SymbolKind::Interface,
                        _ => SymbolKind::Variable,
                    },
                    parameters: None,
                    source_path: None,
                    type_name: typ.to_string(),
                    documentation: None,
                }
            };
            analysis.symbols.insert(name.to_string(), info);
        }

        // Prelude definitions are navigation targets even when not exported.
        for &(module_path, symbols) in config.prelude() {
            if let Ok(resolved) = config.resolve_path(module_path, path) {
                for &name in symbols {
                    let info = analysis.symbols.entry(name.to_string()).or_insert_with(|| {
                        self.builtin_meta.get(name).cloned().unwrap_or(SymbolInfo {
                            kind: SymbolKind::Variable,
                            parameters: None,
                            source_path: None,
                            type_name: name.to_string(),
                            documentation: None,
                        })
                    });
                    info.source_path.get_or_insert_with(|| resolved.clone());
                }
            }
        }
        analysis
    }

    fn diagnostic_to_lsp(&self, diag: &pcb_zen_core::Diagnostic) -> lsp_types::Diagnostic {
        let to_location = |path: &str, span: &starlark::codemap::ResolvedSpan| {
            Some(Location {
                uri: Self::diagnostic_target_uri(path)?,
                range: span_to_range(span),
            })
        };

        let mut related = Vec::new();
        let mut chain_lines = Vec::new();
        let mut current_opt = Some(diag);
        while let Some(current) = current_opt {
            if std::ptr::eq(current, diag) {
                chain_lines.push(current.body.clone());
            } else {
                chain_lines.push(format!("Caused by: {}", current.body));
                if let Some(span) = &current.span
                    && !current.path.is_empty()
                    && let Some(location) = to_location(&current.path, span)
                {
                    related.push(DiagnosticRelatedInformation {
                        location,
                        message: current.body.clone(),
                    });
                }
            }
            related.extend(current.related.iter().filter_map(|reference| {
                Some(DiagnosticRelatedInformation {
                    location: to_location(&reference.path, &reference.span)?,
                    message: reference.message.clone(),
                })
            }));
            current_opt = current.child.as_deref();
        }

        let severity = match diag.severity {
            EvalSeverity::Error => DiagnosticSeverity::ERROR,
            EvalSeverity::Warning => DiagnosticSeverity::WARNING,
            EvalSeverity::Advice => DiagnosticSeverity::HINT,
            EvalSeverity::Disabled => DiagnosticSeverity::INFORMATION,
        };

        lsp_types::Diagnostic {
            range: diag.span.as_ref().map(span_to_range).unwrap_or_default(),
            severity: Some(severity),
            source: Some("diode-star".to_string()),
            message: chain_lines.join("\n"),
            related_information: (!related.is_empty()).then_some(related),
            data: Self::diagnostic_target_uri(&diag.path).map(|uri| json!({ "targetUri": uri })),
            ..Default::default()
        }
    }

    fn position_block_edit(
        &self,
        file_path: &str,
        base_hash: &str,
        rewrite: impl FnOnce(&str) -> (usize, String),
    ) -> Result<PcbPositionEditResponse, ResponseError> {
        let content = match self.get_load_contents(&LspUri::File(PathBuf::from(file_path))) {
            Ok(Some(c)) => c,
            Ok(None) => {
                return Err(rpc_err(
                    INVALID_PARAMS,
                    format!("File not found: {file_path}"),
                ));
            }
            Err(e) => return Err(rpc_err(INTERNAL_ERROR, format!("Failed to read file: {e}"))),
        };
        let actual_hash = content_hash(&content);
        if actual_hash != base_hash {
            return Err(rpc_err(
                CONTENT_MODIFIED,
                format!("Document content changed (expected {base_hash}, found {actual_hash})"),
            ));
        }

        let (block_start, new_block) = rewrite(&content);
        let result_hash = content_hash(&format!("{}{}", &content[..block_start], new_block));
        Ok(PcbPositionEditResponse {
            edit: lsp_types::TextEdit {
                range: LspRange::new(
                    offset_to_lsp_position(&content, block_start),
                    offset_to_lsp_position(&content, content.len()),
                ),
                new_text: new_block,
            },
            base_hash: actual_hash,
            result_hash,
        })
    }

    fn dispatch_custom_request(
        &self,
        req: &server::Request,
    ) -> Option<Result<JsonValue, ResponseError>> {
        fn parse_params<T: serde::de::DeserializeOwned>(
            params: &JsonValue,
            code: i32,
            prefix: &str,
        ) -> Result<T, ResponseError> {
            serde_json::from_value(params.clone())
                .map_err(|e| rpc_err(code, format!("{prefix}: {e}")))
        }
        fn to_json<T: Serialize>(v: &T) -> Result<JsonValue, ResponseError> {
            Ok(serde_json::to_value(v).unwrap())
        }

        match req.method.as_str() {
            "textDocument/signatureHelp" => Some((|| {
                let params: lsp_types::SignatureHelpParams =
                    parse_params(&req.params, 0, "Failed to parse params")?;
                let uri: LspUri = params
                    .text_document_position_params
                    .text_document
                    .uri
                    .try_into()
                    .map_err(|e| rpc_err(0, format!("Invalid URI: {e}")))?;
                let contents = self
                    .get_load_contents(&uri)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let sig_help = match starlark::syntax::AstModule::parse(
                    uri.path().to_string_lossy().as_ref(),
                    contents,
                    &starlark::syntax::Dialect::Extended,
                ) {
                    Ok(ast) => {
                        let pos = params.text_document_position_params.position;
                        signature::signature_help(&ast, pos.line, pos.character, self, &uri)
                    }
                    Err(_) => lsp_types::SignatureHelp {
                        signatures: vec![],
                        active_signature: None,
                        active_parameter: None,
                    },
                };
                to_json(&sig_help)
            })()),
            "viewer/getState" => Some((|| {
                let params: ViewerGetStateParams =
                    parse_params(&req.params, 0, "Failed to parse params")?;
                let state = match &params.uri {
                    LspUri::File(path) => self
                        .get_last_schematic(path)
                        .and_then(|s| serde_json::to_value(&s).ok())
                        .or_else(|| {
                            let mut ctx = EvalContext::from_caches_and_config(
                                Default::default(),
                                self.config_for(path),
                            );
                            if let Some(contents) =
                                self.get_load_contents(&params.uri).ok().flatten()
                            {
                                ctx = ctx.set_source_contents(contents);
                            }
                            ctx.eval()
                                .output
                                .and_then(|fmv| fmv.to_schematic().ok())
                                .and_then(|s| serde_json::to_value(&s).ok())
                        }),
                    _ => None,
                };
                to_json(&ViewerGetStateResponse { state })
            })()),
            "zener/evaluate" => Some((|| {
                let params: ZenerEvaluateParams =
                    parse_params(&req.params, 0, "Failed to parse params")?;
                let LspUri::File(path) = &params.uri else {
                    return Err(rpc_err(
                        0,
                        "Evaluation failed: Only file URIs are supported",
                    ));
                };
                let response = self.evaluate_with_inputs(path, &params.inputs);
                self.set_netlist_subscription(path, &params.inputs);
                to_json(&response)
            })()),
            "pcb/savePositions" => Some((|| {
                info!("Received pcb/savePositions request");
                let params: PcbSavePositionsParams = parse_params(
                    &req.params,
                    INVALID_PARAMS,
                    "Invalid pcb/savePositions params",
                )?;
                info!(
                    "Saving {} position updates and {} deletions to file: {}",
                    params.symbol_positions.len(),
                    params.deleted_symbol_ids.len(),
                    params.file_path
                );
                let to_key = |id: &str| {
                    symbol_id_to_comment_key(id).ok_or_else(|| {
                        rpc_err(INVALID_PARAMS, format!("Invalid symbol ID format: {id}"))
                    })
                };
                let flat_positions = params
                    .symbol_positions
                    .into_iter()
                    .map(|(id, pos)| Ok((to_key(&id)?, pos)))
                    .collect::<Result<BTreeMap<_, _>, _>>()?;
                let deleted_names = params
                    .deleted_symbol_ids
                    .into_iter()
                    .map(|id| to_key(&id))
                    .collect::<Result<Vec<_>, _>>()?;
                let res = self.position_block_edit(&params.file_path, &params.base_hash, |c| {
                    edit_position_comments(c, &flat_positions, &deleted_names)
                })?;
                to_json(&res)
            })()),
            _ => self.custom_request_handler.as_ref().and_then(|handler| {
                match handler(&req.method, &req.params) {
                    Ok(Some(result)) => Some(Ok(result)),
                    Ok(None) => None,
                    Err(err) => Some(Err(rpc_err(INTERNAL_ERROR, err.to_string()))),
                }
            }),
        }
    }
}

impl LspContext for LspEvalContext {
    fn capabilities() -> ServerCapabilities {
        ServerCapabilities {
            signature_help_provider: Some(SignatureHelpOptions {
                trigger_characters: Some(vec!["(".to_string(), ",".to_string()]),
                retrigger_characters: Some(vec![",".to_string()]),
                work_done_progress_options: WorkDoneProgressOptions::default(),
            }),
            ..Default::default()
        }
    }

    fn did_change_file_contents(&self, uri: &LspUri, contents: &str) {
        if let LspUri::File(path) = uri {
            self.store_open_file(path, contents);
            self.maybe_invalidate_symbol_library(path);
            self.maybe_invalidate_resolution_cache(path);
        }
    }

    fn did_close_file(&self, uri: &LspUri) {
        if let LspUri::File(path) = uri {
            self.remove_open_file(path);
            let key = self.normalize_path(path);
            self.netlist_subscriptions.write().unwrap().remove(&key);
            self.last_schematics.write().unwrap().remove(&key);
            self.maybe_invalidate_symbol_library(path);
            self.maybe_invalidate_resolution_cache(path);
        }
    }

    fn did_save_file(&self, uri: &LspUri) {
        if let LspUri::File(path) = uri
            && is_zen_source(path)
        {
            self.resolution_cache.write().unwrap().clear();
        }
    }

    fn watched_file_changed(&self, uri: &LspUri) -> bool {
        let LspUri::File(path) = uri else {
            return false;
        };
        let sym = self.maybe_invalidate_symbol_library(path);
        let res = self.maybe_invalidate_resolution_cache(path);
        sym || res
    }

    fn on_save_diagnostics(&self, uri: &LspUri) -> Vec<lsp_types::Diagnostic> {
        let LspUri::File(path) = uri else {
            return vec![];
        };
        let Some(schematic) = self.get_last_schematic(path) else {
            return vec![];
        };
        let Some(root) = schematic.root() else {
            return vec![];
        };
        if !root.attributes.contains_key(pcb_zen_core::attrs::SIM_SETUP) {
            return vec![];
        }

        let range = root
            .attributes
            .get(pcb_zen_core::attrs::SIM_SETUP_SPAN)
            .and_then(|v| v.string())
            .and_then(parse_sim_setup_span)
            .unwrap_or_default();
        let ngspice_diag = |severity, message| {
            vec![lsp_types::Diagnostic {
                range,
                severity: Some(severity),
                source: Some("ngspice".to_string()),
                message,
                ..Default::default()
            }]
        };

        let mut buf = Vec::new();
        if let Err(e) = pcb_sim::gen_sim(&schematic, &mut buf) {
            return ngspice_diag(DiagnosticSeverity::ERROR, format!("{e}"));
        }
        if pcb_sim::check_ngspice_installed().is_err() {
            return ngspice_diag(
                DiagnosticSeverity::INFORMATION,
                "ngspice is not installed. Install it to enable simulation diagnostics.".into(),
            );
        }

        let zen_dir = path.parent().unwrap_or(Path::new("."));
        let Ok(mut tmp) = tempfile::Builder::new().suffix(".cir").tempfile_in(zen_dir) else {
            return vec![];
        };
        if std::io::Write::write_all(&mut tmp, &buf).is_err() {
            return vec![];
        }

        match pcb_sim::run_ngspice_captured(tmp.path(), zen_dir, Some(SIM_ON_SAVE_TIMEOUT)) {
            Ok(res) if !res.success => ngspice_diag(DiagnosticSeverity::ERROR, res.output),
            Err(e) => ngspice_diag(
                DiagnosticSeverity::ERROR,
                format!("Simulation failed: {e:#}"),
            ),
            _ => vec![],
        }
    }

    fn parse_file_with_contents(&self, uri: &LspUri, content: String) -> LspEvalResult<'_> {
        let LspUri::File(path) = uri else {
            return LspEvalResult {
                diagnostics: vec![],
                ast: None,
                netlist_update: None,
            };
        };

        let workspace_root = self.workspace_root_for(path);
        let config = self.config_for(path);
        let evaluated_content_hash = content_hash(&content);
        let result = EvalContext::from_caches_and_config(Default::default(), config.clone())
            .set_source_contents(content)
            .eval();

        if let Some(output) = &result.output {
            let analysis = self.analyze_module(path, output.star_module(), &config);
            self.analysis
                .write()
                .unwrap()
                .insert(path.clone(), analysis);
        } else if let Some(analysis) = self.analysis.write().unwrap().get_mut(path) {
            // Keep dependency reachability through failed evaluations.
            analysis.symbols.clear();
        }

        let passes: Vec<Box<dyn pcb_zen_core::DiagnosticsPass>> = vec![
            Box::new(pcb_zen_core::FilterHiddenPass),
            Box::new(pcb_zen_core::LspFilterPass::new(workspace_root)),
            Box::new(pcb_zen_core::StylePromotePass),
        ];
        let mut lsp_diagnostics = result.diagnostics.clone();
        lsp_diagnostics.apply_passes(&passes);
        let diagnostics = lsp_diagnostics
            .iter()
            .map(|d| self.diagnostic_to_lsp(d))
            .collect();
        let ast = result.output.as_ref().map(|o| o.ast.clone());
        let parameters = result.output.as_ref().map(|o| o.signature.clone());

        let converted = result
            .output
            .map(|o| o.to_schematic_with_diagnostics())
            .unwrap_or_default();
        let key = self.normalize_path(path);
        let netlist_update = self.get_netlist_inputs(path).map(|inputs| {
            let path = path.clone();
            let uri = uri.clone();
            let mut schematic_result = converted.clone();
            schematic_result.diagnostics.extend(result.diagnostics);
            Box::new(move || {
                let response = if inputs.is_empty() {
                    Self::evaluation_response(
                        parameters,
                        schematic_result,
                        Some(evaluated_content_hash),
                    )
                } else {
                    self.evaluate_with_inputs(&path, &inputs)
                };
                serde_json::to_value(ZenerNetlistUpdateParams {
                    uri,
                    result: response,
                    inputs: (!inputs.is_empty()).then_some(inputs),
                })
                .expect("netlist update contains JSON-serializable data")
            }) as Box<dyn FnOnce() -> JsonValue>
        });

        let mut schematics = self.last_schematics.write().unwrap();
        if let Ok(schematic) = converted.output_result() {
            schematics.insert(key, schematic);
        } else {
            schematics.remove(&key);
        }

        LspEvalResult {
            diagnostics,
            ast: ast.map(Arc::unwrap_or_clone),
            netlist_update,
        }
    }

    fn resolve_load(
        &self,
        path: &str,
        current_file: &LspUri,
        _workspace_root: Option<&Path>,
    ) -> Result<LspUri, String> {
        let LspUri::File(current_path) = current_file else {
            return Err("Cannot resolve load from non-file URI".to_owned());
        };
        self.config_for(current_path)
            .resolve_path(path, current_path)
            .map(LspUri::File)
            .map_err(|e| format!("{e:#}"))
    }

    fn render_as_load(
        &self,
        target: &LspUri,
        current_file: &LspUri,
        _workspace_root: Option<&Path>,
    ) -> Result<String, String> {
        let (LspUri::File(target_path), LspUri::File(current_path)) = (target, current_file) else {
            return Err("Can only render file URIs".to_owned());
        };
        if let (Some(tp), Some(cp)) = (target_path.parent(), current_path.parent())
            && tp == cp
            && let Some(file_name) = target_path.file_name()
        {
            return Ok(format!("./{}", file_name.to_string_lossy()));
        }
        Ok(target_path.to_string_lossy().to_string())
    }

    fn resolve_string_literal(
        &self,
        literal: &str,
        current_file: &LspUri,
        _workspace_root: Option<&Path>,
    ) -> Result<Option<StringLiteralResult>, String> {
        let LspUri::File(current_path) = current_file else {
            return Ok(None);
        };
        if let Ok(resolved) = self
            .config_for(current_path)
            .resolve_path(literal, current_path)
            && resolved.exists()
        {
            return Ok(Some(StringLiteralResult {
                uri: LspUri::File(resolved),
                location_finder: None,
            }));
        }
        Ok(None)
    }

    fn get_load_contents(&self, uri: &LspUri) -> Result<Option<String>, String> {
        match uri {
            LspUri::File(path) => {
                if let Some(contents) = self.open_file_contents(path) {
                    return Ok(Some(contents));
                }
                if self.file_provider.exists(path) {
                    self.file_provider
                        .read_file(path)
                        .map(Some)
                        .map_err(|e| format!("{e:#}"))
                } else {
                    Ok(None)
                }
            }
            LspUri::Starlark(_) => Ok(self.builtin_docs.get(uri).cloned()),
            _ => Ok(None),
        }
    }

    fn get_environment(&self, _uri: &LspUri) -> DocModule {
        DocModule::default()
    }

    fn get_uri_for_global_symbol(
        &self,
        current_file: &LspUri,
        symbol: &str,
    ) -> Result<Option<LspUri>, String> {
        let LspUri::File(path) = current_file else {
            return Ok(None);
        };
        if let Some(target_path) = self
            .analysis
            .read()
            .unwrap()
            .get(path)
            .and_then(|a| a.symbols.get(symbol))
            .and_then(|i| i.source_path.clone())
        {
            return Ok(Some(LspUri::File(target_path)));
        }
        Ok(starlark_uri(symbol).filter(|u| self.builtin_docs.contains_key(u)))
    }

    fn get_completion_meta(&self, current_file: &LspUri, symbol: &str) -> Option<CompletionMeta> {
        let LspUri::File(path) = current_file else {
            return None;
        };
        if let Some(info) = self
            .analysis
            .read()
            .unwrap()
            .get(path)
            .and_then(|a| a.symbols.get(symbol))
            .or_else(|| self.builtin_meta.get(symbol))
        {
            return Some(CompletionMeta {
                kind: None,
                detail: Some(info.type_name.clone()),
                documentation: info.documentation.clone(),
            });
        }
        let doc = self.builtin_docs.get(&starlark_uri(symbol)?)?;
        Some(CompletionMeta {
            kind: Some(lsp_types::CompletionItemKind::FUNCTION),
            detail: Some(doc.lines().next().unwrap_or("").to_string()),
            documentation: Some(doc.clone()),
        })
    }

    fn warm_workspace(&self, workspace_roots: &[PathBuf]) {
        for root in workspace_roots {
            if self.file_provider.exists(&root.join("pcb.toml"))
                && find_workspace_root(self.file_provider.as_ref(), root).is_ok()
            {
                self.resolution_for(root);
            }
        }
    }

    fn is_eager(&self) -> bool {
        self.eager
    }

    fn workspace_files(&self, workspace_roots: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
        let mut files = Vec::new();
        let mut pending = workspace_roots.to_vec();
        while let Some(path) = pending.pop() {
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            if self.file_provider.is_directory(&path) {
                if let Ok(entries) = self.file_provider.list_directory(&path) {
                    pending.extend(
                        entries
                            .into_iter()
                            .filter(|e| !self.file_provider.is_symlink(e)),
                    );
                }
            } else if self.file_provider.exists(&path) && is_zen_source(&path) {
                files.push(path);
            }
        }
        Ok(files)
    }

    fn has_module_dependency(&self, from: &Path, to: &Path) -> bool {
        self.analysis
            .read()
            .unwrap()
            .get(from)
            .is_some_and(|a| a.dependencies.contains(to))
    }

    fn get_custom_hover_for_load(
        &self,
        load_path: &str,
        _symbol_name: &str,
        current_file: &LspUri,
        _workspace_root: Option<&Path>,
    ) -> Result<Option<Hover>, String> {
        let LspUri::File(current_path) = current_file else {
            return Ok(None);
        };
        if let Ok(resolved) = self
            .config_for(current_path)
            .resolve_path(load_path, current_path)
            && resolved.is_dir()
        {
            return Ok(Some(Hover {
                contents: HoverContents::Markup(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: format!("Directory: `{}`", resolved.display()),
                }),
                range: None,
            }));
        }
        Ok(None)
    }

    fn handle_custom_request(
        &self,
        req: &server::Request,
        _initialize_params: &lsp_types::InitializeParams,
    ) -> Option<Response> {
        debug!("Received custom request: method={}", req.method);
        self.dispatch_custom_request(req).map(|res| Response {
            id: req.id.clone(),
            response_result: res,
        })
    }

    fn handle_custom_notification(
        &self,
        _notification: &lsp_server::Notification,
        _initialize_params: &lsp_types::InitializeParams,
    ) {
    }
}

/// Parse a "begin_line:begin_col:end_line:end_col" span string into an LSP Range.
fn parse_sim_setup_span(s: &str) -> Option<LspRange> {
    let [l1, c1, l2, c2]: [u32; 4] = s
        .split(':')
        .map(str::parse)
        .collect::<Result<Vec<_>, _>>()
        .ok()?
        .try_into()
        .ok()?;
    Some(LspRange::new(
        LspPosition::new(l1, c1),
        LspPosition::new(l2, c2),
    ))
}

fn diagnostic_to_info(diag: &pcb_zen_core::Diagnostic) -> DiagnosticInfo {
    let level = match diag.severity {
        EvalSeverity::Error => "error",
        EvalSeverity::Warning => "warning",
        EvalSeverity::Advice | EvalSeverity::Disabled => "info",
    }
    .to_string();
    DiagnosticInfo {
        level,
        message: diag.body.clone(),
        file: Some(diag.path.clone()),
        line: diag.span.as_ref().map(|s| s.begin.line as u32),
        child: diag.child.as_ref().map(|c| Box::new(diagnostic_to_info(c))),
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ViewerGetStateParams {
    uri: LspUri,
}

#[derive(Debug, PartialEq, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ViewerGetStateResponse {
    state: Option<JsonValue>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ZenerEvaluateParams {
    uri: LspUri,
    inputs: HashMap<String, JsonValue>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ZenerEvaluateResponse {
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    parameters: Option<Vec<ParameterInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schematic: Option<JsonValue>,
    diagnostics: Vec<DiagnosticInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_hash: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ZenerNetlistUpdateParams {
    uri: LspUri,
    result: ZenerEvaluateResponse,
    #[serde(skip_serializing_if = "Option::is_none")]
    inputs: Option<HashMap<String, JsonValue>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct DiagnosticInfo {
    level: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    child: Option<Box<DiagnosticInfo>>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PcbSavePositionsParams {
    file_path: String,
    symbol_positions: BTreeMap<String, Position>,
    deleted_symbol_ids: Vec<String>,
    base_hash: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PcbPositionEditResponse {
    edit: lsp_types::TextEdit,
    base_hash: String,
    result_hash: String,
}

#[cfg(test)]
mod tests {
    use super::{LspContext, LspEvalContext, LspUri};
    use lsp_server::Request;
    use lsp_server::RequestId;
    use pcb_zen_core::DiagnosticReference;
    use serde_json::json;
    use starlark::analysis::EvalSeverity;
    use starlark::codemap::ResolvedSpan;
    use std::collections::HashMap;
    use std::fs;
    use std::path::Path;

    #[test]
    fn subscribed_validation_reuses_default_evaluation_and_preserves_custom_inputs()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::write(
            root.join("pcb.toml"),
            "[workspace]\npcb-version = \"0.4\"\n",
        )?;
        let path = root.join("board.zen");
        let uri = LspUri::File(path.clone());
        let source = "label = config(str, default = \"DEFAULT\")\nsignal = Net(label)\n";
        fs::write(&path, source)?;
        let ctx = LspEvalContext::default().set_offline(true);
        ctx.did_change_file_contents(&uri, source);
        ctx.set_netlist_subscription(&path, &HashMap::new());

        let mut previous_id = None;
        for _ in 0..2 {
            let result = ctx.parse_file_with_contents(&uri, source.to_string());
            assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
            let update: super::ZenerNetlistUpdateParams =
                serde_json::from_value(result.netlist_update.unwrap()())?;
            assert!(update.result.success);
            assert!(update.inputs.is_none());
            assert_eq!(
                update.result.content_hash,
                Some(super::content_hash(source))
            );
            assert_eq!(update.result.parameters.unwrap()[0].name, "label");
            let schematic: pcb_sch::Schematic =
                serde_json::from_value(update.result.schematic.unwrap())?;
            let id = schematic.nets["DEFAULT"].id;
            // Net IDs are unique per evaluation: matching IDs prove both consumers
            // use the same evaluation, while a new edit must produce a fresh one.
            assert_eq!(
                ctx.get_last_schematic(&path).unwrap().nets["DEFAULT"].id,
                id
            );
            assert_ne!(previous_id, Some(id));
            previous_id = Some(id);
        }

        let inputs = HashMap::from([("label".to_string(), json!("CUSTOM"))]);
        ctx.set_netlist_subscription(&path, &inputs);
        drop(ctx.parse_file_with_contents(&uri, source.to_string()));
        let result = ctx.parse_file_with_contents(&uri, source.to_string());
        let update: super::ZenerNetlistUpdateParams =
            serde_json::from_value(result.netlist_update.unwrap()())?;
        assert!(result.diagnostics.is_empty());
        assert_eq!(update.inputs, Some(inputs));
        assert!(update.result.success);
        let schematic: pcb_sch::Schematic =
            serde_json::from_value(update.result.schematic.unwrap())?;
        assert!(schematic.nets.contains_key("CUSTOM"));
        assert!(!schematic.nets.contains_key("DEFAULT"));
        assert!(
            ctx.get_last_schematic(&path)
                .unwrap()
                .nets
                .contains_key("DEFAULT")
        );

        ctx.set_netlist_subscription(&path, &HashMap::new());
        let broken = "fail(\"broken edit\")\n";
        ctx.did_change_file_contents(&uri, broken);
        let result = ctx.parse_file_with_contents(&uri, broken.to_string());
        let update: super::ZenerNetlistUpdateParams =
            serde_json::from_value(result.netlist_update.unwrap()())?;
        assert!(!result.diagnostics.is_empty());
        assert!(!update.result.success);
        assert!(update.result.schematic.is_none());
        assert!(!update.result.diagnostics.is_empty());
        assert_eq!(
            update.result.content_hash,
            Some(super::content_hash(broken))
        );
        assert!(ctx.get_last_schematic(&path).is_none());

        ctx.did_close_file(&uri);
        assert!(
            ctx.parse_file_with_contents(&uri, source.to_string())
                .netlist_update
                .is_none()
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn workspace_discovery_follows_only_root_symlinks() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir()?;
        let root = dir.path().join("workspace");
        let linked = dir.path().join("linked");
        let outside = dir.path().join("outside");
        fs::create_dir_all(root.join("sub"))?;
        fs::create_dir_all(root.join(".hidden"))?;
        fs::create_dir(&outside)?;
        fs::write(root.join("board.zen"), "")?;
        fs::write(root.join("sub/part.star"), "")?;
        fs::write(root.join(".hidden/hidden.zen"), "")?;
        fs::write(outside.join("excluded.zen"), "")?;
        symlink(&root, &linked)?;
        symlink(&outside, root.join("external"))?;
        symlink(outside.join("excluded.zen"), root.join("alias.zen"))?;

        let ctx = LspEvalContext::default();
        let mut files = ctx
            .workspace_files(std::slice::from_ref(&linked))
            .map_err(anyhow::Error::msg)?;
        files.sort();
        assert_eq!(
            files,
            vec![linked.join("board.zen"), linked.join("sub/part.star")]
        );
        Ok(())
    }

    #[test]
    fn analysis_omits_disabled_prelude_navigation() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::write(
            root.join("pcb.toml"),
            "[workspace]\npcb-version = \"0.4\"\n",
        )?;
        let board = root.join("board.zen");
        let source = "answer = 42\n";
        fs::write(&board, source)?;
        let ctx = LspEvalContext::default().set_offline(true);
        let stdlib = ctx
            .resolution_for(&board)
            .workspace_info
            .workspace_stdlib_dir();
        // The stdlib is the toolchain's, so parse one of its files in memory.
        let stdlib_file = stdlib.join("interfaces.zen");

        for (path, has_prelude) in [(board, true), (stdlib_file, false)] {
            let uri = LspUri::File(path.clone());
            let result = ctx.parse_file_with_contents(&uri, source.to_string());
            assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
            assert!(result.ast.is_some());
            assert_eq!(
                ctx.analysis.read().unwrap()[&path]
                    .symbols
                    .contains_key("Power"),
                has_prelude
            );
            assert_eq!(
                ctx.get_uri_for_global_symbol(&uri, "Power")
                    .unwrap()
                    .is_some(),
                has_prelude
            );
        }
        Ok(())
    }

    #[test]
    fn analysis_retains_dependencies_on_failure_and_replaces_them_on_success() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::write(
            root.join("pcb.toml"),
            "[workspace]\npcb-version = \"0.4\"\n",
        )?;
        let path = root.join("main.zen");
        let child = root.join("child.zen");
        fs::write(&child, "setting = config(int, default = 7)\n")?;
        let source = "Child = Module(\"./child.zen\")\n";
        fs::write(&path, source)?;
        let uri = LspUri::File(path.clone());
        let ctx = LspEvalContext::default().set_offline(true);

        let result = ctx.parse_file_with_contents(&uri, source.to_string());
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(ctx.has_module_dependency(&path, &child));
        assert_eq!(
            ctx.get_uri_for_global_symbol(&uri, "Child").unwrap(),
            Some(LspUri::File(child.clone()))
        );
        assert_eq!(
            ctx.analysis.read().unwrap()[&path].symbols["Child"].parameters,
            Some(vec![
                "name".to_string(),
                "properties".to_string(),
                "setting".to_string()
            ])
        );
        assert!(
            ctx.get_uri_for_global_symbol(&uri, "Power")
                .unwrap()
                .is_some()
        );

        let failed = ctx.parse_file_with_contents(&uri, "fail(\"broken\")\n".to_string());
        assert!(!failed.diagnostics.is_empty());
        assert!(ctx.has_module_dependency(&path, &child));
        assert!(
            ctx.get_uri_for_global_symbol(&uri, "Child")
                .unwrap()
                .is_none()
        );
        assert!(
            ctx.get_completion_meta(&uri, "Module")
                .unwrap()
                .documentation
                .is_some()
        );

        let replaced = ctx.parse_file_with_contents(&uri, "answer = 42\n".to_string());
        assert!(
            replaced.diagnostics.is_empty(),
            "{:?}",
            replaced.diagnostics
        );
        assert!(!ctx.has_module_dependency(&path, &child));
        assert_eq!(
            ctx.get_completion_meta(&uri, "answer")
                .unwrap()
                .detail
                .as_deref(),
            Some("int")
        );
        Ok(())
    }

    #[test]
    fn closing_document_removes_netlist_subscription() {
        let ctx = LspEvalContext::default();
        let path = std::env::temp_dir().join("subscribed.zen");
        let uri = LspUri::File(path.clone());

        ctx.set_netlist_subscription(&path, &HashMap::new());
        assert_eq!(ctx.get_netlist_inputs(&path), Some(HashMap::new()));

        ctx.did_close_file(&uri);

        assert_eq!(ctx.get_netlist_inputs(&path), None);
    }

    #[test]
    fn symbol_watch_recovers_failed_evaluation_without_reopening_document() -> anyhow::Result<()> {
        use lsp_server::{Connection, Message};
        use std::time::Duration;

        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let source_path = root.join("main.zen");
        let symbol_path = root.join("Part.kicad_sym");
        let uri = url::Url::from_file_path(&source_path).unwrap().to_string();
        let symbol_uri = url::Url::from_file_path(&symbol_path).unwrap().to_string();
        let source = r#"Component(
    name = "U1", skip_bom = True,
    symbol = Symbol(library = "Part.kicad_sym", name = "Part"),
    pins = {"P": builtin.net_type("Net")("N")},
)
"#;
        let symbol = r#"(kicad_symbol_lib (version 20211014) (generator kicad_symbol_editor)
  (symbol "Part" (in_bom yes) (on_board yes)
    (property "Reference" "U" (at 0 0 0))
    (property "Footprint" "Part" (at 0 0 0))
    (symbol "Part_1_1"
      (pin passive line (at 0 0 0) (length 2.54)
        (name "P" (effects (font (size 1.27 1.27))))
        (number "1" (effects (font (size 1.27 1.27))))))))
"#;
        fs::write(
            root.join("pcb.toml"),
            "[workspace]\npcb-version = \"0.4\"\n",
        )?;
        fs::write(&source_path, source)?;
        fs::write(
            &symbol_path,
            symbol.replace("\"Footprint\" \"Part\"", "\"Footprint\" \"Part.kicad_mod\""),
        )?;
        fs::write(
            root.join("Part.kicad_mod"),
            r#"(footprint "Part"
  (version 20240108) (generator "pcbnew") (layer "F.Cu")
  (pad "1" smd rect (at 0 0) (size 1 1) (layers "F.Cu" "F.Paste" "F.Mask")))"#,
        )?;

        let (client, server) = Connection::memory();
        let thread = std::thread::spawn(move || {
            super::server::server_with_connection(
                server,
                LspEvalContext::default().set_offline(true),
            )
        });
        let send = |value| -> anyhow::Result<()> {
            client
                .sender
                .send(serde_json::from_value::<Message>(value)?)?;
            Ok(())
        };
        let receive =
            |field: &str, expected: serde_json::Value| -> anyhow::Result<serde_json::Value> {
                loop {
                    let message = client.receiver.recv_timeout(Duration::from_secs(10))?;
                    let value = serde_json::to_value(message)?;
                    if value[field] == expected {
                        return Ok(value);
                    }
                }
            };
        send(json!({"id": 1, "method": "initialize", "params": {
            "rootUri": url::Url::from_directory_path(&root).unwrap().as_str(),
            "capabilities": {"workspace": {"didChangeWatchedFiles": {"dynamicRegistration": true}}}
        }}))?;
        receive("id", json!(1))?;
        send(json!({"method": "initialized", "params": {}}))?;
        let registration = receive("method", json!("client/registerCapability"))?;
        let watchers = &registration["params"]["registrations"][0]["registerOptions"]["watchers"];
        // These watches must exist before the first evaluation, and include
        // creation/deletion so missing or recreated symbols can recover too.
        assert_eq!(
            watchers,
            &json!([
                {"globPattern": "**/pcb.toml", "kind": 7},
                {"globPattern": "**/*.kicad_sym", "kind": 7}
            ])
        );
        send(json!({"id": registration["id"], "result": null}))?;
        send(
            json!({"method": "textDocument/didOpen", "params": {"textDocument": {
                "uri": uri, "languageId": "starlark", "version": 1, "text": source
            }}}),
        )?;
        send(json!({"id": 2, "method": "zener/evaluate", "params": {"uri": uri, "inputs": {}}}))?;
        let failed = receive("id", json!(2))?;
        assert_eq!(failed["result"]["success"], false, "{failed}");
        assert!(
            failed["result"]["diagnostics"]
                .to_string()
                .contains("Part.kicad_mod.kicad_mod"),
            "{failed}"
        );

        // Only the dependency changes; the open .zen buffer and subscription
        // stay unchanged. Watch notifications must push fresh netlists.
        for (change_type, success) in [(2, true), (3, false), (1, true)] {
            if change_type == 3 {
                fs::remove_file(&symbol_path)?;
            } else {
                fs::write(&symbol_path, symbol)?;
            }
            send(
                json!({"method": "workspace/didChangeWatchedFiles", "params": {"changes": [
                    {"uri": symbol_uri, "type": change_type}
                ]}}),
            )?;
            let update = receive("method", json!("zener/netlistUpdated"))?;
            assert_eq!(update["params"]["uri"], uri);
            assert_eq!(update["params"]["result"]["success"], success, "{update}");
            if success {
                assert_eq!(update["params"]["result"]["diagnostics"], json!([]));
            }
        }

        send(json!({"id": 3, "method": "shutdown", "params": null}))?;
        receive("id", json!(3))?;
        send(json!({"method": "exit", "params": null}))?;
        thread.join().unwrap()?;
        Ok(())
    }

    #[test]
    fn lsp_uses_file_scope_for_navigation_and_evaluation() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let package_dir = root.join("pkg");
        fs::create_dir_all(&package_dir)?;
        let dep_path = package_dir.join("dep.zen");
        let main_path = package_dir.join("main.zen");

        let main_contents = "load(\"./dep.zen\", \"foo\")\n";
        fs::write(
            root.join("pcb.toml"),
            "[workspace]\npcb-version = \"0.4\"\n",
        )?;
        fs::write(package_dir.join("pcb.toml"), "")?;
        fs::write(&main_path, main_contents)?;
        fs::write(&dep_path, "def foo():\n    return 0\n")?;

        let ctx = LspEvalContext::default();
        let main_url = LspUri::File(main_path.clone());
        let dep_url = LspUri::File(dep_path.clone());
        let stdlib_path = root.join(".pcb/stdlib/interfaces.zen");
        let stdlib_url = LspUri::File(stdlib_path.clone());

        assert_eq!(
            ctx.resolve_load("./dep.zen", &main_url, None)
                .map_err(anyhow::Error::msg)?,
            dep_url
        );
        assert_eq!(
            ctx.resolve_load("@stdlib/interfaces.zen", &main_url, None)
                .map_err(anyhow::Error::msg)?,
            stdlib_url
        );

        let stdlib_result =
            ctx.parse_file_with_contents(&stdlib_url, fs::read_to_string(stdlib_path)?);
        assert!(
            stdlib_result.ast.is_some(),
            "expected a loaded stdlib file to use the same evaluable scope"
        );
        assert!(
            stdlib_result.diagnostics.is_empty(),
            "expected no stdlib diagnostics, got {:?}",
            stdlib_result.diagnostics
        );

        ctx.did_change_file_contents(&main_url, main_contents);
        ctx.did_change_file_contents(&dep_url, "def foo():\n    return 1\n");

        let result = ctx.parse_file_with_contents(&main_url, main_contents.to_string());
        assert!(
            result.diagnostics.is_empty(),
            "expected no diagnostics, got {:?}",
            result.diagnostics
        );

        ctx.did_change_file_contents(&dep_url, "def foo(:\n");
        let result = ctx.parse_file_with_contents(&main_url, main_contents.to_string());
        assert!(
            !result.diagnostics.is_empty(),
            "expected diagnostics when dependency buffer is invalid"
        );

        fs::write(&dep_path, "def foo(:\n")?;
        ctx.did_close_file(&dep_url);
        let result = ctx.parse_file_with_contents(&main_url, main_contents.to_string());
        assert!(
            !result.diagnostics.is_empty(),
            "expected diagnostics when dependency falls back to disk"
        );

        Ok(())
    }

    #[test]
    fn lsp_does_not_cache_failed_dependency_resolution() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let main_path = dir.path().join("main.zen");
        let manifest_path = dir.path().join("pcb.toml");

        fs::write(
            &manifest_path,
            r#"[workspace]
pcb-version = "0.4"

[dependencies]
"github.com/acme/dep" = { branch = "main" }
"#,
        )?;
        fs::write(&main_path, "x = 1\n")?;

        let ctx = LspEvalContext::default();
        let workspace_root = ctx.workspace_root_for(&main_path);
        let _ = ctx.resolution_for(&main_path);
        assert!(
            !ctx.resolution_cache
                .read()
                .unwrap()
                .contains_key(&workspace_root),
            "failed dependency resolution should not be cached"
        );

        fs::write(
            &manifest_path,
            r#"[workspace]
pcb-version = "0.4"
"#,
        )?;
        let _ = ctx.resolution_for(&main_path);
        assert!(
            ctx.resolution_cache
                .read()
                .unwrap()
                .contains_key(&workspace_root),
            "successful dependency resolution should be cached"
        );

        Ok(())
    }

    #[test]
    fn warm_workspace_resolves_only_valid_manifest_roots() -> anyhow::Result<()> {
        let workspace = tempfile::tempdir()?;
        let plain_folder = tempfile::tempdir()?;
        let malformed = tempfile::tempdir()?;
        let main_path = workspace.path().join("main.zen");
        fs::write(
            workspace.path().join("pcb.toml"),
            "[workspace]\npcb-version = \"0.4\"\n",
        )?;
        fs::write(&main_path, "x = 1\n")?;
        fs::write(malformed.path().join("pcb.toml"), "[workspace\n")?;

        let ctx = LspEvalContext::default();
        ctx.warm_workspace(&[
            workspace.path().to_path_buf(),
            plain_folder.path().to_path_buf(),
            malformed.path().to_path_buf(),
        ]);

        assert_eq!(
            ctx.resolution_cache
                .read()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            vec![&ctx.workspace_root_for(&main_path)],
            "only the valid manifest root is resolved, under the key evaluation looks up"
        );

        Ok(())
    }

    #[test]
    fn lsp_invalidates_symbol_library_cache_on_edit() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let lib_path = root.join("lib.kicad_sym");
        let main_path = root.join("main.zen");

        let single_symbol = r#"(kicad_symbol_lib
    (symbol "OnlySymbol"
        (property "Reference" "U" (at 0 0 0))
        (symbol "OnlySymbol_0_1"
            (pin input line (at 0 0 0) (length 2.54)
                (name "IN" (effects (font (size 1.27 1.27))))
                (number "1" (effects (font (size 1.27 1.27))))
            )
        )
    )
)"#;

        let multi_symbol = r#"(kicad_symbol_lib
    (symbol "OnlySymbol"
        (property "Reference" "U" (at 0 0 0))
        (symbol "OnlySymbol_0_1"
            (pin input line (at 0 0 0) (length 2.54)
                (name "IN" (effects (font (size 1.27 1.27))))
                (number "1" (effects (font (size 1.27 1.27))))
            )
        )
    )
    (symbol "SecondSymbol"
        (property "Reference" "U" (at 0 0 0))
        (symbol "SecondSymbol_0_1"
            (pin input line (at 0 0 0) (length 2.54)
                (name "IN" (effects (font (size 1.27 1.27))))
                (number "1" (effects (font (size 1.27 1.27))))
            )
        )
    )
)"#;

        let main_contents = "sym = Symbol(\"lib.kicad_sym\")\n";

        fs::write(
            root.join("pcb.toml"),
            "[workspace]\npcb-version = \"0.4\"\n",
        )?;
        fs::write(&lib_path, single_symbol)?;
        fs::write(&main_path, main_contents)?;

        let ctx = LspEvalContext::default();
        let main_url = LspUri::File(main_path.clone());
        let lib_url = LspUri::File(lib_path.clone());

        ctx.did_change_file_contents(&main_url, main_contents);
        let result = ctx.parse_file_with_contents(&main_url, main_contents.to_string());
        assert!(
            result.diagnostics.is_empty(),
            "expected no diagnostics for single symbol library"
        );

        ctx.did_change_file_contents(&lib_url, multi_symbol);
        let result = ctx.parse_file_with_contents(&main_url, main_contents.to_string());
        assert!(
            !result.diagnostics.is_empty(),
            "expected diagnostics for multiple symbols in library"
        );

        ctx.did_close_file(&lib_url);
        let result = ctx.parse_file_with_contents(&main_url, main_contents.to_string());
        assert!(
            result.diagnostics.is_empty(),
            "expected diagnostics to clear after closing edited library"
        );

        Ok(())
    }

    /// Convert an LSP position (line + UTF-16 character) back to a byte
    /// offset, mirroring how a client would apply the returned edit.
    fn lsp_position_to_offset(content: &str, position: lsp_types::Position) -> usize {
        let mut offset = 0;
        for _ in 0..position.line {
            offset += content[offset..].find('\n').map(|i| i + 1).unwrap();
        }
        let mut character = position.character;
        for c in content[offset..].chars() {
            if character == 0 {
                break;
            }
            character -= c.len_utf16() as u32;
            offset += c.len_utf8();
        }
        offset
    }

    fn apply_text_edit(content: &str, edit: &lsp_types::TextEdit) -> String {
        let start = lsp_position_to_offset(content, edit.range.start);
        let end = lsp_position_to_offset(content, edit.range.end);
        format!("{}{}{}", &content[..start], edit.new_text, &content[end..])
    }

    fn save_positions_request(id: i32, path: &std::path::Path, base_hash: &str) -> Request {
        let params = json!({
            "filePath": path.to_str().unwrap(),
            "baseHash": base_hash,
            "symbolPositions": {
                "comp:R1": { "x": 12.5, "y": 30.0, "rotation": 90.0 }
            },
            "deletedSymbolIds": ["comp:C1"],
        });
        Request {
            id: RequestId::from(id),
            method: "pcb/savePositions".to_string(),
            params,
        }
    }

    #[test]
    fn save_positions_with_base_hash_returns_edit_without_writing() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let zen_path = dir.path().canonicalize()?.join("main.zen");
        let disk_contents = "x = 1\n";
        // Buffer diverges from disk: the edit must be computed from the buffer.
        // No trailing newline exercises combined edits without reparsing a
        // regenerated position block at a different byte offset.
        let buffer_contents =
            "x = 1\n\n# pcb:sch C1 x=1.0000 y=2.0000 rot=0\n# pcb:sch C2 x=3.0000 y=4.0000 rot=0";
        fs::write(&zen_path, disk_contents)?;

        let ctx = LspEvalContext::default();
        ctx.did_change_file_contents(&LspUri::File(zen_path.clone()), buffer_contents);

        let base_hash = super::content_hash(buffer_contents);
        let response = ctx
            .handle_custom_request(
                &save_positions_request(1, &zen_path, &base_hash),
                &lsp_types::InitializeParams::default(),
            )
            .expect("request should be handled");

        let result = response.response_result.expect("request should succeed");
        assert_eq!(result["baseHash"], json!(base_hash));

        let edit: lsp_types::TextEdit = serde_json::from_value(result["edit"].clone())?;
        let updated = apply_text_edit(buffer_contents, &edit);
        assert!(updated.contains("# pcb:sch R1 x=12.5000 y=30.0000 rot=90"));
        assert!(!updated.contains("# pcb:sch C1"));
        assert!(updated.contains("# pcb:sch C2 x=3.0000 y=4.0000 rot=0"));
        assert_eq!(result["resultHash"], json!(super::content_hash(&updated)));

        // Neither disk nor the overlay was touched.
        assert_eq!(fs::read_to_string(&zen_path)?, disk_contents);
        assert_eq!(
            ctx.open_file_contents(&zen_path).as_deref(),
            Some(buffer_contents)
        );

        Ok(())
    }

    #[test]
    fn save_positions_with_stale_base_hash_returns_content_modified() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let zen_path = dir.path().canonicalize()?.join("main.zen");
        fs::write(&zen_path, "x = 1\n")?;

        let ctx = LspEvalContext::default();
        let response = ctx
            .handle_custom_request(
                &save_positions_request(1, &zen_path, &super::content_hash("stale")),
                &lsp_types::InitializeParams::default(),
            )
            .expect("request should be handled");

        let error = response
            .response_result
            .expect_err("stale hash should be rejected");
        assert_eq!(error.code, super::CONTENT_MODIFIED);
        // The file was not modified.
        assert_eq!(fs::read_to_string(&zen_path)?, "x = 1\n");

        Ok(())
    }

    #[test]
    fn save_positions_without_deleted_symbol_ids_is_rejected() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let zen_path = dir.path().canonicalize()?.join("main.zen");
        let contents = "x = 1\n\n# pcb:sch C1 x=1.0000 y=2.0000 rot=0\n";
        fs::write(&zen_path, contents)?;

        let ctx = LspEvalContext::default();
        let mut request = save_positions_request(1, &zen_path, &super::content_hash(contents));
        request
            .params
            .as_object_mut()
            .unwrap()
            .remove("deletedSymbolIds");
        let response = ctx
            .handle_custom_request(&request, &lsp_types::InitializeParams::default())
            .expect("request should be handled");

        let error = response
            .response_result
            .expect_err("missing deletedSymbolIds should fail");
        assert_eq!(error.code, super::INVALID_PARAMS);
        assert_eq!(fs::read_to_string(&zen_path)?, contents);

        Ok(())
    }

    #[test]
    fn save_positions_without_base_hash_is_rejected() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let zen_path = dir.path().canonicalize()?.join("main.zen");
        let contents = "x = 1\n";
        fs::write(&zen_path, contents)?;

        let ctx = LspEvalContext::default();
        let mut request = save_positions_request(1, &zen_path, "unused");
        let params = request.params.as_object_mut().unwrap();
        params.remove("baseHash");
        let response = ctx
            .handle_custom_request(&request, &lsp_types::InitializeParams::default())
            .expect("request should be handled");

        let error = response
            .response_result
            .expect_err("missing baseHash should fail");
        assert_eq!(error.code, super::INVALID_PARAMS);
        assert_eq!(fs::read_to_string(&zen_path)?, contents);

        Ok(())
    }

    #[test]
    fn custom_request_handler_handles_method() {
        let ctx = LspEvalContext::default().with_custom_request_handler(|method, params| {
            if method != "pcb/resolveDatasheet" {
                return Ok(None);
            }

            Ok(Some(json!({
                "ok": true,
                "echo": params
            })))
        });

        let req = Request {
            id: RequestId::from(1),
            method: "pcb/resolveDatasheet".to_string(),
            params: json!({
                "datasheetUrl": "https://example.com/datasheet.pdf"
            }),
        };

        let response = ctx
            .handle_custom_request(&req, &lsp_types::InitializeParams::default())
            .expect("custom request should be handled");

        assert_eq!(
            response.response_result.expect("request should succeed"),
            json!({
                "ok": true,
                "echo": {
                    "datasheetUrl": "https://example.com/datasheet.pdf"
                }
            })
        );
    }

    #[test]
    fn diagnostic_target_uri_parses_file_paths_before_urls() {
        let path = if cfg!(windows) {
            r"C:\Users\project\child.zen"
        } else {
            "/tmp/child.zen"
        };

        let url = LspEvalContext::diagnostic_target_uri(path).expect("path should resolve");
        assert_eq!(url.scheme().map(|scheme| scheme.as_str()), Some("file"));
    }

    #[test]
    fn diagnostic_target_uri_still_accepts_non_file_urls() {
        let url = LspEvalContext::diagnostic_target_uri("starlark:stdlib/foo.zen")
            .expect("URL should resolve");
        assert_eq!(url.scheme().map(|scheme| scheme.as_str()), Some("starlark"));
    }

    #[test]
    fn diagnostic_target_uri_encodes_bracketed_paths() {
        let path = std::env::temp_dir().join("board[rev2].zen");
        let uri = LspEvalContext::diagnostic_target_uri(&path.to_string_lossy())
            .expect("path should resolve");

        assert!(uri.as_str().contains("board%5Brev2%5D.zen"));
    }

    #[test]
    fn diagnostic_conversion_skips_invalid_related_uri() {
        let diagnostic = pcb_zen_core::Diagnostic::new(
            "primary diagnostic",
            EvalSeverity::Error,
            Path::new("main.zen"),
        )
        .with_related(DiagnosticReference {
            path: String::new(),
            span: ResolvedSpan::default(),
            message: "invalid related location".to_owned(),
        });

        let lsp_diagnostic = LspEvalContext::default().diagnostic_to_lsp(&diagnostic);

        assert!(lsp_diagnostic.related_information.is_none());
    }
}
