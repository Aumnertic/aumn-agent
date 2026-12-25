//! Typed Abstract Syntax Tree (AST), Source Span Diagnostics, and Static Tool
//! Dependency Analyzer for the Safe CodeAct Pipeline DSL.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Byte and 1-indexed line/column coordinates in a CodeAct script.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSpan {
    pub start_byte: usize,
    pub end_byte: usize,
    pub line: usize,
    pub column: usize,
}

impl SourceSpan {
    pub fn new(start_byte: usize, end_byte: usize, line: usize, column: usize) -> Self {
        Self {
            start_byte,
            end_byte: end_byte.max(start_byte),
            line: line.max(1),
            column: column.max(1),
        }
    }

    pub fn merge(self, end: Self) -> Self {
        Self {
            start_byte: self.start_byte.min(end.start_byte),
            end_byte: self.end_byte.max(end.end_byte),
            line: self.line,
            column: self.column,
        }
    }

    /// Formats a human- and LLM-readable diagnostic snippet with caret underlining.
    pub fn format_diagnostic(&self, source: &str, message: &str) -> String {
        let target_line = source
            .lines()
            .nth(self.line.saturating_sub(1))
            .unwrap_or("");
        let caret_offset = self.column.saturating_sub(1);
        let width = self
            .end_byte
            .saturating_sub(self.start_byte)
            .clamp(1, 32);
        let pad = " ".repeat(caret_offset);
        let carets = "^".repeat(width);
        format!(
            "line {}, col {}: {}\n  | {}\n  | {}{}",
            self.line, self.column, message, target_line, pad, carets
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOp {
    Not,
    Neg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    NullCoalesce,
    Range,
}

impl fmt::Display for BinaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sym = match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Rem => "%",
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::And => "&&",
            Self::Or => "||",
            Self::NullCoalesce => "??",
            Self::Range => "..",
        };
        f.write_str(sym)
    }
}

/// Expression node in the CodeAct DSL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Expr {
    Null(SourceSpan),
    Bool(bool, SourceSpan),
    Int(i64, SourceSpan),
    Float(f64, SourceSpan),
    Str(String, SourceSpan),
    Ident(String, SourceSpan),
    List(Vec<Expr>, SourceSpan),
    Map(Vec<(String, Expr)>, SourceSpan),
    Member {
        target: Box<Expr>,
        field: String,
        optional: bool,
        span: SourceSpan,
    },
    Index {
        target: Box<Expr>,
        index: Box<Expr>,
        span: SourceSpan,
    },
    JsonPath {
        target: Box<Expr>,
        path: String,
        span: SourceSpan,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
        span: SourceSpan,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
        span: SourceSpan,
    },
    Pipe {
        input: Box<Expr>,
        stage: Box<Expr>,
        span: SourceSpan,
    },
    Lambda {
        params: Vec<String>,
        body: Vec<Stmt>,
        span: SourceSpan,
    },
    Call {
        callee: String,
        args: Vec<Expr>,
        span: SourceSpan,
    },
    ToolCall {
        tool_name: String,
        args: Box<Expr>,
        span: SourceSpan,
    },
    ParallelList {
        branches: Vec<Expr>,
        span: SourceSpan,
    },
}

impl Expr {
    pub fn span(&self) -> SourceSpan {
        match self {
            Self::Null(s)
            | Self::Bool(_, s)
            | Self::Int(_, s)
            | Self::Float(_, s)
            | Self::Str(_, s)
            | Self::Ident(_, s)
            | Self::List(_, s)
            | Self::Map(_, s) => *s,
            Self::Member { span, .. }
            | Self::Index { span, .. }
            | Self::JsonPath { span, .. }
            | Self::Unary { span, .. }
            | Self::Binary { span, .. }
            | Self::Pipe { span, .. }
            | Self::Lambda { span, .. }
            | Self::Call { span, .. }
            | Self::ToolCall { span, .. }
            | Self::ParallelList { span, .. } => *span,
        }
    }
}

/// Statement node in the CodeAct DSL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Stmt {
    Let {
        name: String,
        mutable: bool,
        value: Expr,
        span: SourceSpan,
    },
    Assign {
        name: String,
        value: Expr,
        span: SourceSpan,
    },
    If {
        cond: Expr,
        then_body: Vec<Stmt>,
        else_body: Option<Vec<Stmt>>,
        span: SourceSpan,
    },
    For {
        item_var: String,
        index_var: Option<String>,
        iterable: Expr,
        body: Vec<Stmt>,
        span: SourceSpan,
    },
    ParallelFor {
        item_var: String,
        iterable: Expr,
        body: Vec<Stmt>,
        out_binding: Option<String>,
        span: SourceSpan,
    },
    TryCatch {
        try_body: Vec<Stmt>,
        err_var: String,
        catch_body: Vec<Stmt>,
        span: SourceSpan,
    },
    Assert {
        cond: Expr,
        message: Option<String>,
        span: SourceSpan,
    },
    Return {
        value: Option<Expr>,
        span: SourceSpan,
    },
    ExprStmt {
        expr: Expr,
        span: SourceSpan,
    },
}

/// Parsed CodeAct script ready for static inspection and gas-metered execution.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Program {
    pub statements: Vec<Stmt>,
}

impl Program {
    /// Statically extracts every explicit `tool::name(...)` or literal
    /// `call_tool("name", ...)` invocation so permission policies can pre-check
    /// required tool capabilities prior to script execution.
    pub fn referenced_tools(&self) -> BTreeSet<String> {
        let mut set = BTreeSet::new();
        for stmt in &self.statements {
            collect_tools_stmt(stmt, &mut set);
        }
        set
    }

    pub fn ast_node_count(&self) -> usize {
        self.statements.iter().map(count_stmt_nodes).sum()
    }
}

fn collect_tools_stmt(stmt: &Stmt, out: &mut BTreeSet<String>) {
    match stmt {
        Stmt::Let { value, .. } | Stmt::Assign { value, .. } => collect_tools_expr(value, out),
        Stmt::If {
            cond,
            then_body,
            else_body,
            ..
        } => {
            collect_tools_expr(cond, out);
            for s in then_body {
                collect_tools_stmt(s, out);
            }
            if let Some(eb) = else_body {
                for s in eb {
                    collect_tools_stmt(s, out);
                }
            }
        }
        Stmt::For { iterable, body, .. } | Stmt::ParallelFor { iterable, body, .. } => {
            collect_tools_expr(iterable, out);
            for s in body {
                collect_tools_stmt(s, out);
            }
        }
        Stmt::TryCatch {
            try_body,
            catch_body,
            ..
        } => {
            for s in try_body {
                collect_tools_stmt(s, out);
            }
            for s in catch_body {
                collect_tools_stmt(s, out);
            }
        }
        Stmt::Assert { cond, .. } => collect_tools_expr(cond, out),
        Stmt::Return { value: Some(v), .. } => collect_tools_expr(v, out),
        Stmt::Return { value: None, .. } => {}
        Stmt::ExprStmt { expr, .. } => collect_tools_expr(expr, out),
    }
}

fn collect_tools_expr(expr: &Expr, out: &mut BTreeSet<String>) {
    match expr {
        Expr::ToolCall {
            tool_name, args, ..
        } => {
            out.insert(tool_name.clone());
            collect_tools_expr(args, out);
        }
        Expr::Call { callee, args, .. } => {
            if callee == "call_tool"
                && let Some(Expr::Str(lit, _)) = args.first()
            {
                out.insert(lit.clone());
            }
            for a in args {
                collect_tools_expr(a, out);
            }
        }
        Expr::List(items, _) | Expr::ParallelList { branches: items, .. } => {
            for i in items {
                collect_tools_expr(i, out);
            }
        }
        Expr::Map(entries, _) => {
            for (_, v) in entries {
                collect_tools_expr(v, out);
            }
        }
        Expr::Member { target, .. } | Expr::JsonPath { target, .. } | Expr::Unary { expr: target, .. } => {
            collect_tools_expr(target, out);
        }
        Expr::Index { target, index, .. } => {
            collect_tools_expr(target, out);
            collect_tools_expr(index, out);
        }
        Expr::Binary { left, right, .. } | Expr::Pipe { input: left, stage: right, .. } => {
            collect_tools_expr(left, out);
            collect_tools_expr(right, out);
        }
        Expr::Lambda { body, .. } => {
            for s in body {
                collect_tools_stmt(s, out);
            }
        }
        _ => {}
    }
}

fn count_stmt_nodes(stmt: &Stmt) -> usize {
    match stmt {
        Stmt::Let { value, .. } | Stmt::Assign { value, .. } | Stmt::ExprStmt { expr: value, .. } => {
            1 + count_expr_nodes(value)
        }
        Stmt::If {
            cond,
            then_body,
            else_body,
            ..
        } => {
            1 + count_expr_nodes(cond)
                + then_body.iter().map(count_stmt_nodes).sum::<usize>()
                + else_body
                    .as_ref()
                    .map_or(0, |b| b.iter().map(count_stmt_nodes).sum())
        }
        Stmt::For { iterable, body, .. } | Stmt::ParallelFor { iterable, body, .. } => {
            1 + count_expr_nodes(iterable) + body.iter().map(count_stmt_nodes).sum::<usize>()
        }
        Stmt::TryCatch {
            try_body,
            catch_body,
            ..
        } => {
            1 + try_body.iter().map(count_stmt_nodes).sum::<usize>()
                + catch_body.iter().map(count_stmt_nodes).sum::<usize>()
        }
        Stmt::Assert { cond, .. } => 1 + count_expr_nodes(cond),
        Stmt::Return { value, .. } => 1 + value.as_ref().map_or(0, count_expr_nodes),
    }
}

fn count_expr_nodes(expr: &Expr) -> usize {
    match expr {
        Expr::List(xs, _) | Expr::ParallelList { branches: xs, .. } => {
            1 + xs.iter().map(count_expr_nodes).sum::<usize>()
        }
        Expr::Map(kvs, _) => 1 + kvs.iter().map(|(_, v)| count_expr_nodes(v)).sum::<usize>(),
        Expr::Member { target, .. } | Expr::JsonPath { target, .. } | Expr::Unary { expr: target, .. } => {
            1 + count_expr_nodes(target)
        }
        Expr::Index { target, index, .. }
        | Expr::Binary { left: target, right: index, .. }
        | Expr::Pipe { input: target, stage: index, .. } => {
            1 + count_expr_nodes(target) + count_expr_nodes(index)
        }
        Expr::Lambda { body, .. } => 1 + body.iter().map(count_stmt_nodes).sum::<usize>(),
        Expr::Call { args, .. } => 1 + args.iter().map(count_expr_nodes).sum::<usize>(),
        Expr::ToolCall { args, .. } => 1 + count_expr_nodes(args),
        _ => 1,
    }
}
