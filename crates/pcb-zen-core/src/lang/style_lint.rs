use std::collections::HashSet;
use std::path::Path;

use pcb_sexpr::{Span, edit::Edit};
use starlark::codemap::ResolvedSpan;
use starlark::syntax::{
    AstModule,
    ast::{
        ArgumentP, AssignTargetP, AstExpr, AstLiteral, AstNoPayload, AstStmt, ExprP, LoadArgP,
        StmtP,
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
    for stmt in &top_level {
        match &stmt.node {
            StmtP::Load(load) if load.module.node.ends_with("interfaces.zen") => {
                for LoadArgP { local, .. } in &load.args {
                    interface_names.insert(local.node.ident.to_owned());
                }
            }
            StmtP::Assign(assign)
                if let AssignTargetP::Identifier(ident) = &assign.lhs.node
                    && let ExprP::Call(fun, _) = &assign.rhs.node
                    && let ExprP::Identifier(callee) = &fun.node
                    && callee.node.ident == "interface" =>
            {
                interface_names.insert(ident.node.ident.to_owned());
            }
            _ => {}
        }
    }

    let mut linter = StyleLinter {
        ast,
        path: Path::new(ast.codemap().filename()),
        fixable,
        interface_names,
        diagnostics: Vec::new(),
    };
    for stmt in &top_level {
        linter.lint_stmt(stmt);
    }
    linter.diagnostics
}

pub(crate) fn is_ast_style_diagnostic(diagnostic: &Diagnostic) -> bool {
    diagnostic
        .downcast_error_ref::<crate::lang::error::CategorizedDiagnostic>()
        .is_some_and(|c| c.kind.starts_with("style."))
}

struct StyleLinter<'a> {
    ast: &'a AstModule,
    fixable: bool,
    path: &'a Path,
    interface_names: HashSet<String>,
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
        if let Some(call) = DirectStyleCall::classify(&expr.node, &self.interface_names)
            && let Some((arg, explicit_name)) = first_positional_string_arg(&expr.node)
        {
            let span = self.ast.codemap().file_span(arg.span).resolve_span();
            self.diagnostics
                .extend(call.explicit_name_diagnostic(explicit_name, span, self.path));
        }
        expr.visit_expr(|child| self.lint_expr(child));
    }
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
