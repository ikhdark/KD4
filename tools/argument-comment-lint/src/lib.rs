#![feature(rustc_private)]

mod comment_parser;

extern crate rustc_ast;
extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_lexer;
extern crate rustc_lint;
extern crate rustc_middle;
extern crate rustc_parse;
extern crate rustc_session;
extern crate rustc_span;

use clippy_utils::diagnostics::span_lint_and_help;
use clippy_utils::diagnostics::span_lint_and_sugg;
use clippy_utils::fn_def_id;
use clippy_utils::is_res_lang_ctor;
use clippy_utils::peel_blocks;
use clippy_utils::source::snippet;
use rustc_ast::LitKind;
use rustc_errors::Applicability;
use rustc_hir::Expr;
use rustc_hir::ExprKind;
use rustc_hir::LangItem;
use rustc_hir::UnOp;
use rustc_hir::def::DefKind;
use rustc_lint::LateContext;
use rustc_lint::LateLintPass;
use rustc_parse::lexer::nfc_normalize;
use rustc_span::BytePos;
use rustc_span::Span;
use rustc_span::Symbol;
use std::cell::RefCell;
use std::collections::HashMap;

use crate::comment_parser::parse_argument_comment;
use crate::comment_parser::parse_argument_comment_prefix;
use crate::comment_parser::argument_comment_ranges;

dylint_linting::dylint_library!();

#[unsafe(no_mangle)]
pub fn register_lints(_sess: &rustc_session::Session, lint_store: &mut rustc_lint::LintStore) {
    lint_store.register_lints(&[
        ARGUMENT_COMMENT_MISMATCH,
        UNCOMMENTED_ANONYMOUS_LITERAL_ARGUMENT,
    ]);
    lint_store.register_late_pass(|_| Box::<ArgumentCommentLint>::default());
}

rustc_session::declare_lint! {
    /// ### What it does
    ///
    /// Checks `/*param*/` argument comments and verifies that the comment
    /// matches the resolved callee parameter name.
    ///
    /// ### Why is this bad?
    ///
    /// A mismatched comment is worse than no comment because it actively
    /// misleads the reader.
    ///
    /// ### Known problems
    ///
    /// This lint only runs when the callee resolves to a concrete function or
    /// method with available parameter names.
    ///
    /// ### Example
    ///
    /// ```text
    /// fn create_openai_url(base_url: Option<String>) -> String {
    ///     String::new()
    /// }
    ///
    /// create_openai_url(/*api_base*/ None);
    /// ```
    ///
    /// Use instead:
    ///
    /// ```text
    /// fn create_openai_url(base_url: Option<String>) -> String {
    ///     String::new()
    /// }
    ///
    /// create_openai_url(/*base_url*/ None);
    /// ```
    pub ARGUMENT_COMMENT_MISMATCH,
    Warn,
    "argument comment does not match the resolved parameter name"
}

rustc_session::declare_lint! {
    /// ### What it does
    ///
    /// Requires a `/*param*/` comment before anonymous literal-like
    /// arguments such as `None`, booleans, and numeric literals.
    /// A method's sole non-self argument is exempt when its name matches the
    /// method name.
    ///
    /// ### Why is this bad?
    ///
    /// Bare literal-like arguments make call sites harder to read because the
    /// meaning of the value is hidden in the callee signature.
    ///
    /// ### Known problems
    ///
    /// This lint is opinionated, so it is `allow` by default.
    ///
    /// ### Example
    ///
    /// ```text
    /// fn create_openai_url(base_url: Option<String>) -> String {
    ///     String::new()
    /// }
    ///
    /// create_openai_url(None);
    /// ```
    ///
    /// Use instead:
    ///
    /// ```text
    /// fn create_openai_url(base_url: Option<String>) -> String {
    ///     String::new()
    /// }
    ///
    /// create_openai_url(/*base_url*/ None);
    /// ```
    pub UNCOMMENTED_ANONYMOUS_LITERAL_ARGUMENT,
    Allow,
    "anonymous literal-like argument is missing a `/*param*/` comment"
}

#[derive(Default)]
pub struct ArgumentCommentLint {
    comments: RefCell<HashMap<BytePos, Vec<(usize, usize)>>>,
}

enum CallKind {
    Function,
    Method { name: Symbol },
}

rustc_session::impl_lint_pass!(
    ArgumentCommentLint => [ARGUMENT_COMMENT_MISMATCH, UNCOMMENTED_ANONYMOUS_LITERAL_ARGUMENT]
);

impl<'tcx> LateLintPass<'tcx> for ArgumentCommentLint {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if expr.span.from_expansion() {
            return;
        }

        match expr.kind {
            ExprKind::Call(callee, args) => {
                self.check_call(cx, expr, callee.span, args, CallKind::Function);
            }
            ExprKind::MethodCall(method, receiver, args, _) => {
                self.check_call(
                    cx,
                    expr,
                    receiver.span,
                    args,
                    CallKind::Method {
                        name: method.ident.name,
                    },
                );
            }
            _ => {}
        }
    }
}

impl ArgumentCommentLint {
    fn check_call<'tcx>(
        &self,
        cx: &LateContext<'tcx>,
        call: &'tcx Expr<'tcx>,
        first_gap_anchor: Span,
        args: &'tcx [Expr<'tcx>],
        call_kind: CallKind,
    ) {
        let Some(def_id) = fn_def_id(cx, call) else {
            return;
        };
        if !def_id.is_local() && !is_workspace_crate_name(cx.tcx.crate_name(def_id.krate).as_str())
        {
            return;
        }
        if !matches!(cx.tcx.def_kind(def_id), DefKind::Fn | DefKind::AssocFn) {
            return;
        }

        // Method parameter lists include `self`, which is not present in `args`.
        let (parameter_offset, method_name) = match &call_kind {
            CallKind::Function => (0, None),
            CallKind::Method { name } => (1, Some(name.as_str())),
        };
        let parameter_names = cx.tcx.fn_arg_idents(def_id);
        for (index, arg) in args.iter().enumerate() {
            let Some(expected_name) = parameter_names.get(index + parameter_offset) else {
                continue;
            };
            let Some(expected_name) = expected_name else {
                continue;
            };
            let expected_name = expected_name.name.as_str();
            if !is_meaningful_parameter_name(expected_name) {
                continue;
            }

            // Macro-expanded spans point into the macro definition, so read the source around
            // their call sites instead.
            let arg_span = arg.span.source_callsite();
            let boundary_span = if index == 0 {
                first_gap_anchor
            } else {
                args[index - 1].span
            }
            .source_callsite();
            let gap_span = boundary_span.between(arg_span);
            let source_map = cx.tcx.sess.source_map();
            let argument_comment = source_map
                .span_to_source(gap_span, |source, lo, hi| {
                    Ok(source.get(lo..hi).and_then(parse_argument_comment).map(str::to_owned))
                })
                .ok()
                .flatten()
                .or_else(|| {
                    let arg_start = arg_span.shrink_to_lo();
                    source_map.span_to_source(arg_start, |source, end, _| {
                        let Some(prefix) = source.get(..end) else { return Ok(None) };
                        let first = end.saturating_sub(64);
                        let first = (first..=end)
                            .find(|&offset| source.is_char_boundary(offset))
                            .unwrap_or(end);
                        let window = &prefix[first..];
                        if !window.contains("/*") || !window.trim_end().ends_with("*/") {
                            return Ok(None);
                        }
                        let file = source_map.lookup_source_file(arg_start.lo()).start_pos;
                        let trimmed_end = first + window.trim_end().len();
                        let mut comments = self.comments.borrow_mut();
                        let comments = comments.entry(file).or_insert_with(|| argument_comment_ranges(source));
                        let comment = comments.binary_search_by_key(&trimmed_end, |&(_, end)| end)
                            .ok()
                            .and_then(|index| {
                                let (start, end) = comments[index];
                                (start >= first).then(|| source[start + 2..end - 2].to_owned())
                            });
                        Ok(comment)
                    }).ok().flatten()
                })
                .or_else(|| {
                    source_map.span_to_source(arg_span, |source, lo, hi| {
                        Ok(source.get(lo..hi).and_then(parse_argument_comment_prefix).map(str::to_owned))
                    }).ok().flatten()
                });

            if let Some(actual_name) = argument_comment {
                // Rust normalizes identifiers to NFC; comment snippets retain their spelling.
                if actual_name != expected_name
                    && (actual_name.is_ascii()
                        || nfc_normalize(&actual_name).as_str() != expected_name)
                {
                    span_lint_and_help(
                        cx,
                        ARGUMENT_COMMENT_MISMATCH,
                        arg_span,
                        format!(
                            "argument comment `/*{actual_name}*/` does not match parameter `{expected_name}`"
                        ),
                        None,
                        format!("use `/*{expected_name}*/`"),
                    );
                }
                continue;
            }

            // Don't require a clarifying comment for self-documenting arguments whose names
            // match the method.
            if args.len() == 1 && method_name == Some(expected_name) {
                continue;
            }

            // Only literals written at the call site need a comment.
            if arg.span.from_expansion() || !is_anonymous_literal_like(cx, arg) {
                continue;
            }

            let arg_text = snippet(cx, arg_span, "..");
            span_lint_and_sugg(
                cx,
                UNCOMMENTED_ANONYMOUS_LITERAL_ARGUMENT,
                arg.span,
                format!("anonymous literal-like argument for parameter `{expected_name}`"),
                "prepend the parameter name comment",
                format!("/*{expected_name}*/ {arg_text}"),
                Applicability::MachineApplicable,
            );
        }
    }
}

fn is_anonymous_literal_like(cx: &LateContext<'_>, expr: &Expr<'_>) -> bool {
    let expr = peel_blocks(expr);
    match expr.kind {
        ExprKind::Lit(lit) => !matches!(
            lit.node,
            LitKind::Str(..) | LitKind::ByteStr(..) | LitKind::CStr(..) | LitKind::Char(..)
        ),
        ExprKind::Unary(UnOp::Neg, inner) => matches!(peel_blocks(inner).kind, ExprKind::Lit(_)),
        ExprKind::Path(qpath) => {
            is_res_lang_ctor(cx, cx.qpath_res(&qpath, expr.hir_id), LangItem::OptionNone)
        }
        _ => false,
    }
}

fn is_meaningful_parameter_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('_')
}

fn is_workspace_crate_name(name: &str) -> bool {
    name.starts_with("codex_")
}
