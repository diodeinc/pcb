use anyhow::Result;
use lsp_types::{ParameterInformation, ParameterLabel, SignatureHelp, SignatureInformation};
use pcb_starlark_lsp::server::{LspContext, LspUri};
use starlark::codemap::{CodeMap, ResolvedPos};
use starlark::syntax::ast::*;
use starlark::syntax::{AstModule, Dialect};
use starlark_syntax::syntax::module::AstModuleFields;
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug)]
pub(crate) struct Call {
    pub(crate) function_name: String,
    pub(crate) current_argument: CallArgument,
}

#[derive(Debug)]
pub(crate) enum CallArgument {
    Positional(usize),
    Named(String),
    None,
}

fn parse_file_ast(path: &Path) -> Option<AstModule> {
    let contents = std::fs::read_to_string(path).ok()?;
    let mut dialect = Dialect::Extended;
    dialect.enable_f_strings = true;
    AstModule::parse(&path.to_string_lossy(), contents, &dialect).ok()
}

/// Return any function invocations enclosing the 0-based cursor `(line, character)`.
pub(crate) fn calls_at_position(ast: &AstModule, line: u32, character: u32) -> Result<Vec<Call>> {
    let mut out = Vec::new();
    let pos = ResolvedPos {
        line: line as usize,
        column: character as usize,
    };
    ast.statement()
        .visit_expr(|expr| visit_expr_recursive(expr, ast.codemap(), pos, &mut out));
    Ok(out)
}

fn visit_expr_recursive<P: AstPayload>(
    expr: &AstExprP<P>,
    codemap: &CodeMap,
    pos: ResolvedPos,
    out: &mut Vec<Call>,
) {
    if !codemap.resolve_span(expr.span).contains(pos) {
        return;
    }
    if let ExprP::Call(target, args) = &expr.node
        && let ExprP::Identifier(ident) = &target.node
    {
        let current_argument = args
            .args
            .iter()
            .enumerate()
            .find_map(|(idx, arg)| {
                if !codemap.resolve_span(arg.span).contains(pos) {
                    return None;
                }
                match &arg.node {
                    ArgumentP::Positional(_) => Some(CallArgument::Positional(idx)),
                    ArgumentP::Named(name, _) => Some(CallArgument::Named(name.node.clone())),
                    _ => None,
                }
            })
            .unwrap_or(if args.args.is_empty() {
                CallArgument::None
            } else {
                CallArgument::Positional(args.args.len())
            });
        out.push(Call {
            function_name: ident.node.ident.clone(),
            current_argument,
        });
    }
    expr.visit_expr(|e| visit_expr_recursive(e, codemap, pos, out));
}

/// Search the AST for the first `def` with the given `name` and return its parameter names.
pub(crate) fn find_def_params<P: AstPayload>(
    stmt: &AstStmtP<P>,
    name: &str,
) -> Option<Vec<String>> {
    match &stmt.node {
        StmtP::Def(def) if def.name.ident == name => Some(
            def.params
                .iter()
                .filter_map(|p| p.split().0.map(|i| i.node.ident.clone()))
                .collect(),
        ),
        StmtP::Statements(ss) => ss.iter().find_map(|s| find_def_params(s, name)),
        StmtP::If(_, body) => find_def_params(body, name),
        StmtP::For(f) => find_def_params(&f.body, name),
        _ => None,
    }
}

/// Inspect `load()` statements in `ast`, returning `(alias -> params, alias -> target URI)`.
pub fn load_symbols_info<T: LspContext>(
    ast: &AstModule,
    ctx: &T,
    current_uri: &LspUri,
) -> (HashMap<String, Vec<String>>, HashMap<String, LspUri>) {
    let mut param_map = HashMap::new();
    let mut uri_map = HashMap::new();

    ast.statement().visit_stmt(|stmt| {
        let StmtP::Load(load) = &stmt.node else {
            return;
        };
        let Ok(target_uri) = ctx.resolve_load(&load.module.node, current_uri, None) else {
            return;
        };
        for LoadArgP { local, .. } in &load.args {
            uri_map.insert(local.node.ident.clone(), target_uri.clone());
        }
        if let LspUri::File(path) = &target_uri
            && let Some(target_ast) = parse_file_ast(path)
        {
            for LoadArgP { local, their, .. } in &load.args {
                if let Some(params) = find_def_params(target_ast.statement(), &their.node)
                    && !params.is_empty()
                {
                    param_map.insert(local.node.ident.clone(), params);
                }
            }
        }
    });

    (param_map, uri_map)
}

/// Produce an LSP [`SignatureHelp`] value for the given AST and cursor position.
pub fn signature_help<T: LspContext>(
    ast: &AstModule,
    line: u32,
    character: u32,
    ctx: &T,
    current_uri: &LspUri,
) -> SignatureHelp {
    let calls = calls_at_position(ast, line, character).unwrap_or_default();
    let Some(call) = calls.last() else {
        return SignatureHelp {
            signatures: vec![],
            active_signature: None,
            active_parameter: None,
        };
    };

    let mut params = find_def_params(ast.statement(), &call.function_name).unwrap_or_default();

    if params.is_empty()
        && let Ok(Some(target_uri)) =
            ctx.get_uri_for_global_symbol(current_uri, &call.function_name)
    {
        match &target_uri {
            LspUri::File(path) => {
                if let Some(target_ast) = parse_file_ast(path) {
                    params = find_def_params(target_ast.statement(), &call.function_name)
                        .unwrap_or_default();
                }
            }
            LspUri::Starlark(_) => {
                if let Some(doc) = ctx
                    .get_completion_meta(current_uri, &call.function_name)
                    .and_then(|m| m.documentation)
                {
                    params = parse_params_from_builtin_doc(&doc);
                }
            }
            _ => {}
        }
    }

    if params.is_empty()
        && let Some(p) = load_symbols_info(ast, ctx, current_uri)
            .0
            .remove(&call.function_name)
    {
        params = p;
    }

    let label = format!("{}({})", call.function_name, params.join(", "));
    let parameters = params
        .iter()
        .map(|p| ParameterInformation {
            label: ParameterLabel::Simple(p.clone()),
            documentation: None,
        })
        .collect();
    let active_parameter = match &call.current_argument {
        CallArgument::Positional(i) => Some(*i as u32),
        CallArgument::Named(name) => params.iter().position(|p| p == name).map(|i| i as u32),
        CallArgument::None => None,
    };

    SignatureHelp {
        signatures: vec![SignatureInformation {
            label,
            documentation: None,
            parameters: Some(parameters),
            active_parameter,
        }],
        active_signature: Some(0),
        active_parameter,
    }
}

fn parse_params_from_builtin_doc(doc: &str) -> Vec<String> {
    doc.lines()
        .map(str::trim_start)
        .filter(|l| l.starts_with("def "))
        .find_map(|line| {
            let open = line.find('(')?;
            let close = line[open + 1..].find(')')?;
            Some(
                line[open + 1..open + 1 + close]
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        s.trim_start_matches('*')
                            .split([':', '='])
                            .next()
                            .unwrap_or("")
                            .trim()
                            .to_string()
                    })
                    .collect(),
            )
        })
        .unwrap_or_default()
}
