use std::collections::HashSet;
use std::path::Path;

use pcb_sexpr::{Span, edit::Edit};
use starlark::codemap::ResolvedSpan;
use starlark::errors::EvalSeverity;
use starlark::syntax::{
    AstModule,
    ast::{
        ArgumentP, AssignTargetP, AstArgument, AstExpr, AstLiteral, AstNoPayload, AstStmt, ExprP,
        LoadArgP, StmtP,
    },
};
use starlark_syntax::syntax::{
    module::AstModuleFields, top_level_stmts::top_level_stmts, uniplate::Visit,
};

use crate::{Diagnostic, lang::naming};

#[derive(Clone, Copy)]
enum DirectStyleCall {
    Io,
    Config,
    Net,
    Interface,
}

impl DirectStyleCall {
    fn classify(expr: &ExprP<AstNoPayload>, interface_names: &HashSet<String>) -> Option<Self> {
        let ExprP::Call(fun, _) = expr else {
            return None;
        };
        let ExprP::Identifier(ident) = &fun.node else {
            return None;
        };
        match ident.node.ident.as_str() {
            "io" | "input" | "output" => Some(Self::Io),
            "config" => Some(Self::Config),
            "Net" | "Power" | "Ground" | "NotConnected" | "Analog" | "Gpio" | "Pwm" => {
                Some(Self::Net)
            }
            name if interface_names.contains(name) => Some(Self::Interface),
            _ => None,
        }
    }

    fn explicit_name_diagnostic(
        self,
        name: &str,
        span: ResolvedSpan,
        path: &Path,
    ) -> Option<Diagnostic> {
        match self {
            Self::Io => naming::check_uppercase_name(
                "io() name",
                naming::STYLE_NAMING_IO,
                name,
                Some(span),
                path,
            ),
            Self::Config => naming::check_snake_case_name(
                "config() name",
                naming::STYLE_NAMING_CONFIG,
                name,
                Some(span),
                path,
            ),
            Self::Net => naming::check_uppercase_name(
                "Net() name",
                naming::STYLE_NAMING_NET,
                name,
                Some(span),
                path,
            ),
            Self::Interface => naming::check_uppercase_name(
                "interface() name",
                naming::STYLE_NAMING_INTERFACE,
                name,
                Some(span),
                path,
            ),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Io => "io()",
            Self::Config => "config()",
            Self::Net => "Net()",
            Self::Interface => "interface()",
        }
    }
}

/// Style diagnostics of `ast`, with fixes attached when `fixable`.
pub(crate) fn ast_style_lints(ast: &AstModule, fixable: bool) -> Vec<Diagnostic> {
    let top_level = top_level_stmts(ast.statement());
    let mut interface_names = HashSet::new();
    // Names a top-level `def`, non-stdlib `load()`, or assignment of anything
    // but a `builtin.` value rebinds, so calls to them are not the prelude's.
    let mut shadowed = HashSet::new();
    for stmt in &top_level {
        match &stmt.node {
            StmtP::Load(load) => {
                let stdlib = load.module.node.starts_with("@stdlib/");
                for LoadArgP { local, .. } in &load.args {
                    if load.module.node.ends_with("interfaces.zen") {
                        interface_names.insert(local.node.ident.to_owned());
                    }
                    if !stdlib {
                        shadowed.insert(local.node.ident.to_owned());
                    }
                }
            }
            StmtP::Def(def) => {
                shadowed.insert(def.name.ident.to_owned());
            }
            StmtP::Assign(assign) if let AssignTargetP::Identifier(ident) = &assign.lhs.node => {
                if let ExprP::Call(fun, _) = &assign.rhs.node
                    && let ExprP::Identifier(callee) = &fun.node
                    && callee.node.ident == "interface"
                {
                    interface_names.insert(ident.node.ident.to_owned());
                }
                if !matches!(&assign.rhs.node, ExprP::Dot(obj, _)
                    if matches!(&obj.node, ExprP::Identifier(id) if id.node.ident == "builtin"))
                {
                    shadowed.insert(ident.node.ident.to_owned());
                }
            }
            _ => {}
        }
    }

    let mut linter = StyleLinter {
        ast,
        path: Path::new(ast.codemap().filename()),
        fixable,
        interface_names,
        shadowed,
        diagnostics: Vec::new(),
    };
    for stmt in &top_level {
        linter.lint_stmt(stmt);
    }
    linter.diagnostics
}

const IO_DEFAULT_DEPRECATED: &str = "deprecated.io_default";

/// Whether `diagnostic` came from [`ast_style_lints`], so it is about the source, not one instance.
pub(crate) fn is_ast_style_diagnostic(diagnostic: &Diagnostic) -> bool {
    diagnostic
        .downcast_error_ref::<crate::lang::error::CategorizedDiagnostic>()
        .is_some_and(|c| c.kind.starts_with("style.") || c.kind == IO_DEFAULT_DEPRECATED)
}

struct StyleLinter<'a> {
    ast: &'a AstModule,
    fixable: bool,
    path: &'a Path,
    interface_names: HashSet<String>,
    shadowed: HashSet<String>,
    diagnostics: Vec<Diagnostic>,
}

impl StyleLinter<'_> {
    fn lint_stmt(&mut self, stmt: &AstStmt) {
        if let StmtP::Assign(assign) = &stmt.node
            && let AssignTargetP::Identifier(ident) = &assign.lhs.node
            && let Some(call) = DirectStyleCall::classify(&assign.rhs.node, &self.interface_names)
        {
            let name = ident.node.ident.as_str();
            let lhs_span = self.ast.codemap().file_span(assign.lhs.span).resolve_span();
            let assign_diag = match call {
                DirectStyleCall::Io => naming::check_io_naming(name, Some(lhs_span), self.path),
                DirectStyleCall::Config => {
                    naming::check_config_naming(name, Some(lhs_span), self.path)
                }
                DirectStyleCall::Net | DirectStyleCall::Interface => None,
            };
            self.diagnostics.extend(assign_diag);

            if let Some((arg, explicit_name)) = first_positional_string_arg(&assign.rhs.node)
                && explicit_name == name
            {
                let span = self.ast.codemap().file_span(arg.span).resolve_span();
                let diag = naming::redundant_name_diagnostic(
                    call.label(),
                    explicit_name,
                    Some(span),
                    self.path,
                );
                // Only config() is safe to autofix; dropping an explicit net/io name can change design semantics.
                let fix = (self.fixable && matches!(call, DirectStyleCall::Config))
                    .then(|| argument_deletion(self.ast, arg))
                    .flatten();
                self.diagnostics
                    .push(diag.with_fix(fix.into_iter().collect()));
            }
        }
        stmt.visit_children(|child| match child {
            Visit::Stmt(s) => self.lint_stmt(s),
            Visit::Expr(e) => self.lint_expr(e),
        });
    }

    fn lint_expr(&mut self, expr: &AstExpr) {
        let call = DirectStyleCall::classify(&expr.node, &self.interface_names);
        if let Some(call) = call
            && let Some((arg, explicit_name)) = first_positional_string_arg(&expr.node)
        {
            let span = self.ast.codemap().file_span(arg.span).resolve_span();
            self.diagnostics
                .extend(call.explicit_name_diagnostic(explicit_name, span, self.path));
        }
        // Only workspace code can act on a deprecation; packages such as stdlib forward `default=`.
        if self.fixable
            && let Some(DirectStyleCall::Io) = call
            && let ExprP::Call(fun, call_args) = &expr.node
            && let ExprP::Identifier(ident) = &fun.node
            && !self.shadowed.contains(&ident.node.ident)
        {
            self.lint_io_default(&call_args.args);
        }
        expr.visit_expr(|child| self.lint_expr(child));
    }

    /// `io(T, default=V)` is the deprecated spelling of `io(V)`.
    fn lint_io_default(&mut self, args: &[AstArgument]) {
        let Some((index, value)) = args
            .iter()
            .enumerate()
            .find_map(|(i, arg)| match &arg.node {
                ArgumentP::Named(name, value) if name.node == "default" => Some((i, value)),
                _ => None,
            })
        else {
            return;
        };
        if matches!(&value.node, ExprP::Identifier(id) if id.node.ident == "None") {
            return;
        }
        let span = self
            .ast
            .codemap()
            .file_span(args[index].span)
            .resolve_span();
        let diag = Diagnostic::categorized(
            &self.path.to_string_lossy(),
            "io() parameter `default` is deprecated; pass the default as the template, `io(default)`",
            IO_DEFAULT_DEPRECATED,
            EvalSeverity::Warning,
        )
        .with_span(Some(span));
        let open_default = matches!(&value.node, ExprP::Call(callee, _)
            if matches!(&callee.node, ExprP::Identifier(id) if id.node.ident == "NotConnected"));
        let fix = if open_default
            && !["Net", "NotConnected"]
                .iter()
                .any(|n| self.shadowed.contains(*n))
        {
            io_default_fix(self.ast, args, index, value)
        } else {
            Vec::new()
        };
        self.diagnostics.push(diag.with_fix(fix));
    }
}

/// Edits rewriting `io(Net, default=NotConnected())` to `io(NotConnected())`,
/// the one case where the template declares the same io: an open net has no
/// identity to lose, and `NotConnected()` is a `Net`, so another type would
/// widen what callers may pass. The call must be `io(Net, ...)` or
/// `io("NAME", Net, ...)`, with no `typ=`, `*args`, or `**kwargs`.
fn io_default_fix(
    ast: &AstModule,
    args: &[AstArgument],
    index: usize,
    value: &AstExpr,
) -> Vec<Edit> {
    let source = ast.codemap().source();
    let mut positionals = Vec::new();
    for arg in args {
        match &arg.node {
            ArgumentP::Positional(e) => positionals.push(e),
            ArgumentP::Named(name, _) if name.node != "typ" => {}
            _ => return Vec::new(),
        }
    }
    let is_str = |e: &AstExpr| matches!(e.node, ExprP::Literal(AstLiteral::String(_)));
    let typ = match positionals.as_slice() {
        [name, typ, ..] if is_str(name) => typ,
        [typ] if !is_str(typ) => typ,
        _ => return Vec::new(),
    };
    if !matches!(&typ.node, ExprP::Identifier(id) if id.node.ident == "Net") {
        return Vec::new();
    }

    // `default=` follows the type, so deleting from the end of the argument before it
    // takes its separator and keeps the layout of the arguments around it.
    let deletion = Span::new(
        args[index - 1].span.end().get() as usize,
        args[index].span.end().get() as usize,
    );
    if source[deletion.start..deletion.end].contains('#') {
        return Vec::new();
    }
    vec![
        Edit {
            span: Span::new(
                typ.span.begin().get() as usize,
                typ.span.end().get() as usize,
            ),
            text: source[value.span.begin().get() as usize..value.span.end().get() as usize]
                .to_owned(),
        },
        Edit::delete(deletion),
    ]
}

fn first_positional_string_arg(expr: &ExprP<AstNoPayload>) -> Option<(&AstExpr, &str)> {
    let ExprP::Call(_, args) = expr else {
        return None;
    };
    let arg = args.args.iter().find_map(|arg| match &arg.node {
        ArgumentP::Positional(e) => Some(e),
        _ => None,
    })?;
    let ExprP::Literal(AstLiteral::String(s)) = &arg.node else {
        return None;
    };
    Some((arg, s.node.as_str()))
}

fn argument_deletion(ast: &AstModule, arg: &AstExpr) -> Option<Edit> {
    let source = ast.codemap().source();
    let (start, end) = (
        arg.span.begin().get() as usize,
        arg.span.end().get() as usize,
    );
    let rest = source[end..].trim_start();
    let end = match rest.strip_prefix(',') {
        Some(rest) => source.len() - rest.trim_start_matches([' ', '\t']).len(),
        None => end,
    };
    rest.starts_with([',', ')'])
        .then(|| Edit::delete(Span::new(start, end)))
}
