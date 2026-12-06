use std::collections::{HashMap, HashSet};
use std::path::Path;

use pcb_sexpr::{Span, edit::Edit};
use starlark::codemap::ResolvedSpan;
use starlark::errors::EvalSeverity;
use starlark::syntax::{
    AstModule,
    ast::{
        ArgumentP, AssignTargetP, AstArgument, AstExpr, AstLiteral, AstNoPayload, AstStmt, ClauseP,
        ExprP, StmtP,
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

/// Visit writes in one lexical scope, including destructuring and branch/loop bodies,
/// but not writes inside nested functions.
fn scope_writes<'a>(stmt: &'a AstStmt, f: &mut impl FnMut(&'a str)) {
    match &stmt.node {
        StmtP::Assign(assign) => assign.lhs.visit_lvalue(|id| f(&id.ident)),
        StmtP::AssignModify(lhs, ..) => lhs.visit_lvalue(|id| f(&id.ident)),
        StmtP::For(for_) => for_.var.visit_lvalue(|id| f(&id.ident)),
        StmtP::Load(load) => load.args.iter().for_each(|arg| f(&arg.local.ident)),
        StmtP::Def(def) => return f(&def.name.ident),
        _ => {}
    }
    stmt.visit_stmt(|child| scope_writes(child, f));
}

// Only track names whose identity matters for the io deprecation and its edit.
type IoBindings<'a> = HashMap<&'a str, &'a str>;

fn builtin_io_name<'a>(expr: &AstExpr, bindings: &IoBindings<'a>) -> Option<&'a str> {
    match &expr.node {
        ExprP::Identifier(id) => bindings.get(id.ident.as_str()).copied(),
        ExprP::Dot(obj, attr) if matches!(&obj.node, ExprP::Identifier(id) if bindings.get(id.ident.as_str()) == Some(&"builtin")) => {
            match attr.node.as_str() {
                "io" => Some("io"),
                "not_connected" => Some("NotConnected"),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Style diagnostics of `ast`, with fixes attached when `fixable`.
pub(crate) fn ast_style_lints(ast: &AstModule, fixable: bool) -> Vec<Diagnostic> {
    let top_level = top_level_stmts(ast.statement());
    let mut interface_names = HashSet::new();
    for stmt in &top_level {
        match &stmt.node {
            StmtP::Load(load) if load.module.node.ends_with("interfaces.zen") => {
                interface_names.extend(load.args.iter().map(|arg| arg.local.ident.clone()));
            }
            StmtP::Assign(assign)
                if let AssignTargetP::Identifier(ident) = &assign.lhs.node
                    && let ExprP::Call(fun, _) = &assign.rhs.node
                    && matches!(&fun.node, ExprP::Identifier(id) if id.ident == "interface") =>
            {
                interface_names.insert(ident.ident.clone());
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
    let mut bindings: IoBindings = ["io", "input", "output", "Net", "NotConnected", "builtin"]
        .into_iter()
        .map(|name| (name, name))
        .collect();
    let mut writes = HashMap::new();
    scope_writes(ast.statement(), &mut |name| {
        bindings.remove(name);
        *writes.entry(name).or_insert(0) += 1;
    });
    for stmt in top_level {
        // A later assignment is not evidence of what an earlier call invokes.
        linter.lint_stmt(stmt, &bindings);
        match &stmt.node {
            StmtP::Load(load) => {
                for arg in &load.args {
                    let name = arg.local.ident.as_str();
                    let origin = arg.their.node.as_str();
                    if writes[name] == 1
                        && matches!(
                            (load.module.node.as_str(), origin),
                            ("@stdlib/io.zen", "io" | "input" | "output")
                                | (
                                    "@stdlib/nets.zen" | "@stdlib/interfaces.zen",
                                    "Net" | "NotConnected"
                                )
                        )
                    {
                        bindings.insert(name, origin);
                    }
                }
            }
            StmtP::Assign(assign)
                if let AssignTargetP::Identifier(ident) = &assign.lhs.node
                    && writes[ident.ident.as_str()] == 1
                    && let Some(origin) = builtin_io_name(&assign.rhs, &bindings) =>
            {
                bindings.insert(&ident.ident, origin);
            }
            _ => {}
        }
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
    diagnostics: Vec<Diagnostic>,
}

impl StyleLinter<'_> {
    fn lint_stmt(&mut self, stmt: &AstStmt, bindings: &IoBindings) {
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
            Visit::Stmt(s) if let StmtP::Def(def) = &stmt.node => {
                let mut locals = bindings.clone();
                for id in def.params.iter().filter_map(|p| p.ident()) {
                    locals.remove(id.ident.as_str());
                }
                scope_writes(s, &mut |name| {
                    locals.remove(name);
                });
                self.lint_stmt(s, &locals);
            }
            Visit::Stmt(s) => self.lint_stmt(s, bindings),
            Visit::Expr(e) => self.lint_expr(e, bindings),
        });
    }

    fn lint_expr(&mut self, expr: &AstExpr, bindings: &IoBindings) {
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
            && let ExprP::Call(fun, call_args) = &expr.node
            && matches!(
                builtin_io_name(fun, bindings),
                Some("io" | "input" | "output")
            )
        {
            self.lint_io_default(&call_args.args, bindings);
        }
        let mut locals;
        let bindings = match &expr.node {
            ExprP::Lambda(lambda) => {
                locals = bindings.clone();
                for param in &lambda.params {
                    param.visit_expr(|e| self.lint_expr(e, bindings));
                    if let Some(id) = param.ident() {
                        locals.remove(id.ident.as_str());
                    }
                }
                return self.lint_expr(&lambda.body, &locals);
            }
            ExprP::ListComprehension(_, first, clauses)
            | ExprP::DictComprehension(_, first, clauses) => {
                // Conservatively omit a fix anywhere in the comprehension if its target shadows a name.
                locals = bindings.clone();
                for for_ in
                    std::iter::once(&**first).chain(clauses.iter().filter_map(|c| match c {
                        ClauseP::For(f) => Some(f),
                        _ => None,
                    }))
                {
                    for_.var.visit_lvalue(|id| {
                        locals.remove(id.ident.as_str());
                    });
                }
                &locals
            }
            _ => bindings,
        };
        expr.visit_expr(|child| self.lint_expr(child, bindings));
    }

    /// `io(T, default=V)` is the deprecated spelling of `io(V)`.
    fn lint_io_default(&mut self, args: &[AstArgument], bindings: &IoBindings) {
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
        let fix = if matches!(&value.node, ExprP::Call(callee, _)
            if builtin_io_name(callee, bindings) == Some("NotConnected"))
        {
            io_default_fix(self.ast, args, index, value, bindings)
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
    bindings: &IoBindings,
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
    if builtin_io_name(typ, bindings) != Some("Net") {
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

#[cfg(test)]
mod tests {
    use super::*;
    use starlark::syntax::Dialect;

    #[test]
    fn deprecated_io_checks_the_bindings_of_the_callee_type_and_template() {
        // None: not our API. Some(false): deprecated but not safe to rewrite.
        // Some(true): both a diagnostic and a fix.
        for (source, expected) in [
            (
                "def apply(io):\n    return io(Net, default=NotConnected())",
                None,
            ),
            (
                "def f():\n    io, x = names\n    return io(Net, default=NotConnected())",
                None,
            ),
            (
                "[io(Net, default=NotConnected()) for io in callbacks]",
                None,
            ),
            ("lambda io: io(Net, default=NotConnected())", None),
            ("io = builtin.config\nio(Net, default=NotConnected())", None),
            (
                "load(\"@stdlib/units.zen\", io=\"Voltage\")\nio(Net, default=NotConnected())",
                None,
            ),
            (
                "def f(Net):\n    return io(Net, default=NotConnected())",
                Some(false),
            ),
            (
                "def f(NotConnected):\n    return input(Net, default=NotConnected())",
                Some(false),
            ),
            (
                "load(\"@stdlib/units.zen\", Net=\"Voltage\")\nio(Net, default=NotConnected())",
                Some(false),
            ),
            (
                "load(\"@stdlib/nets.zen\", T=\"Net\")\nio(T, default=Net(\"SHARED\"))\nNet = NotConnected",
                Some(false),
            ),
            (
                "def f():\n    return output(Net, default=NotConnected())",
                Some(true),
            ),
            (
                "declare = builtin.io\ndeclare(Net, default=NotConnected())",
                Some(true),
            ),
            (
                "load(\"@stdlib/nets.zen\", T=\"Net\", open_net=\"NotConnected\")\nio(T, default=open_net())",
                Some(true),
            ),
        ] {
            let ast = AstModule::parse("test.zen", source.to_owned(), &Dialect::Extended).unwrap();
            let fixes: Vec<_> = ast_style_lints(&ast, true)
                .into_iter()
                .filter(|d| {
                    d.downcast_error_ref::<crate::lang::error::CategorizedDiagnostic>()
                        .is_some_and(|e| e.kind == IO_DEFAULT_DEPRECATED)
                })
                .map(|d| !d.fix.is_empty())
                .collect();
            assert_eq!(fixes.as_slice(), expected.as_slice(), "{source}");
        }
    }
}
