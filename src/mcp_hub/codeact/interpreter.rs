//! Deterministic, Gas-Metered, Heap-Bounded Async CodeAct Interpreter.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::mcp_hub::codeact::ast::{BinaryOp, Expr, Program, SourceSpan, Stmt, UnaryOp};
use crate::mcp_hub::codeact::jsonpath::evaluate_jsonpath;
use crate::mcp_hub::codeact::stdlib::{call_pure_stdlib, is_pure_stdlib_fn};
use crate::mcp_hub::codeact::tool_binding::BoundToolInvoker;
use crate::mcp_hub::codeact::value::{CodeActValue, LambdaClosure};

/// Hard resource ceiling protecting the host process from runaway scripts,
/// infinite loops, memory bombs, or unbounded wall-clock stalls.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionBudget {
    pub max_gas: u64,
    pub max_value_bytes: usize,
    pub max_loop_iterations: usize,
    pub max_recursion_depth: usize,
    pub max_wall_time_ms: u64,
    pub max_return_bytes: usize,
}

impl Default for ExecutionBudget {
    fn default() -> Self {
        Self {
            max_gas: 250_000,
            max_value_bytes: 16 * 1024 * 1024,
            max_loop_iterations: 10_000,
            max_recursion_depth: 32,
            max_wall_time_ms: 30_000,
            max_return_bytes: 32 * 1024,
        }
    }
}

/// Shared atomic gas counter safe across `parallel` branches.
#[derive(Clone, Debug)]
pub struct GasMeter {
    consumed: Arc<AtomicU64>,
    limit: u64,
}

impl GasMeter {
    pub fn new(limit: u64) -> Self {
        Self {
            consumed: Arc::new(AtomicU64::new(0)),
            limit: limit.max(1),
        }
    }

    pub fn charge(&self, units: u64) -> Result<(), String> {
        let prev = self.consumed.fetch_add(units, Ordering::Relaxed);
        if prev.saturating_add(units) > self.limit {
            Err(format!("gas budget exhausted (limit: {} units)", self.limit))
        } else {
            Ok(())
        }
    }

    pub fn consumed(&self) -> u64 {
        self.consumed.load(Ordering::Relaxed)
    }
}

#[derive(Debug, Clone)]
struct BindingCell {
    value: CodeActValue,
    mutable: bool,
}

#[derive(Debug, Clone, Default)]
struct ScopeStack {
    frames: Vec<BTreeMap<String, BindingCell>>,
}

impl ScopeStack {
    fn with_globals(globals: BTreeMap<String, CodeActValue>) -> Self {
        let mut root = BTreeMap::new();
        for (k, v) in globals {
            root.insert(
                k,
                BindingCell {
                    value: v,
                    mutable: false,
                },
            );
        }
        Self { frames: vec![root] }
    }

    fn push_frame(&mut self) {
        self.frames.push(BTreeMap::new());
    }

    fn pop_frame(&mut self) {
        if self.frames.len() > 1 {
            self.frames.pop();
        }
    }

    fn define(&mut self, name: String, value: CodeActValue, mutable: bool) {
        if let Some(top) = self.frames.last_mut() {
            top.insert(name, BindingCell { value, mutable });
        }
    }

    fn assign(&mut self, name: &str, value: CodeActValue) -> Result<(), String> {
        for frame in self.frames.iter_mut().rev() {
            if let Some(cell) = frame.get_mut(name) {
                if !cell.mutable {
                    return Err(format!(
                        "cannot reassign immutable variable `{name}` (declare with `let mut`)"
                    ));
                }
                cell.value = value;
                return Ok(());
            }
        }
        Err(format!("assignment to undeclared variable `{name}`"))
    }

    fn lookup(&self, name: &str) -> Option<CodeActValue> {
        for frame in self.frames.iter().rev() {
            if let Some(cell) = frame.get(name) {
                return Some(cell.value.clone());
            }
        }
        None
    }

    fn snapshot_all(&self) -> BTreeMap<String, CodeActValue> {
        let mut flat = BTreeMap::new();
        for frame in &self.frames {
            for (k, cell) in frame {
                flat.insert(k.clone(), cell.value.clone());
            }
        }
        flat
    }
}

enum ControlFlow {
    Next(CodeActValue),
    Return(CodeActValue),
}

#[derive(Clone)]
struct InterpreterEnv {
    source: Arc<str>,
    budget: ExecutionBudget,
    gas: GasMeter,
    tools: BoundToolInvoker,
    in_parallel: bool,
    depth: usize,
}

impl InterpreterEnv {
    fn check_value_size(&self, val: &CodeActValue, span: SourceSpan) -> Result<(), String> {
        let bytes = val.logical_byte_size();
        if bytes > self.budget.max_value_bytes {
            Err(span.format_diagnostic(
                &self.source,
                &format!(
                    "value memory footprint ({bytes} bytes) exceeds max_value_bytes ({})",
                    self.budget.max_value_bytes
                ),
            ))
        } else {
            Ok(())
        }
    }
}

type EvalStmtFuture<'a> = Pin<Box<dyn Future<Output = Result<ControlFlow, String>> + Send + 'a>>;
type EvalExprFuture<'a> = Pin<Box<dyn Future<Output = Result<CodeActValue, String>> + Send + 'a>>;

/// Executes a compiled `Program` under strict gas, memory, and wall-clock budgets.
pub async fn run_program(
    source: &str,
    program: &Program,
    globals: BTreeMap<String, CodeActValue>,
    budget: ExecutionBudget,
    tools: BoundToolInvoker,
) -> Result<(CodeActValue, u64, u64), String> {
    let gas = GasMeter::new(budget.max_gas);
    let wall_limit = Duration::from_millis(budget.max_wall_time_ms.max(50));
    let env = InterpreterEnv {
        source: Arc::from(source),
        budget,
        gas: gas.clone(),
        tools,
        in_parallel: false,
        depth: 0,
    };
    let mut scopes = ScopeStack::with_globals(globals);
    let started = Instant::now();

    let exec = tokio::time::timeout(wall_limit, eval_block(&env, &mut scopes, &program.statements, false)).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    match exec {
        Err(_) => Err(format!(
            "CodeAct script timed out after {} ms",
            wall_limit.as_millis()
        )),
        Ok(Err(e)) => Err(e),
        Ok(Ok(ControlFlow::Next(v) | ControlFlow::Return(v))) => Ok((v, gas.consumed(), elapsed_ms)),
    }
}

fn eval_block<'a>(
    env: &'a InterpreterEnv,
    scopes: &'a mut ScopeStack,
    stmts: &'a [Stmt],
    push_scope: bool,
) -> EvalStmtFuture<'a> {
    Box::pin(async move {
        if push_scope {
            scopes.push_frame();
        }
        let mut last = CodeActValue::Null;
        for stmt in stmts {
            match eval_stmt(env, scopes, stmt).await {
                Ok(ControlFlow::Next(v)) => last = v,
                Ok(ControlFlow::Return(v)) => {
                    if push_scope {
                        scopes.pop_frame();
                    }
                    return Ok(ControlFlow::Return(v));
                }
                Err(e) => {
                    if push_scope {
                        scopes.pop_frame();
                    }
                    return Err(e);
                }
            }
        }
        if push_scope {
            scopes.pop_frame();
        }
        Ok(ControlFlow::Next(last))
    })
}

fn eval_stmt<'a>(
    env: &'a InterpreterEnv,
    scopes: &'a mut ScopeStack,
    stmt: &'a Stmt,
) -> EvalStmtFuture<'a> {
    Box::pin(async move {
        env.gas.charge(1)?;
        match stmt {
            Stmt::Let {
                name,
                mutable,
                value,
                span,
            } => {
                let v = eval_expr(env, scopes, value).await?;
                env.check_value_size(&v, *span)?;
                scopes.define(name.clone(), v, *mutable);
                Ok(ControlFlow::Next(CodeActValue::Null))
            }
            Stmt::Assign { name, value, span } => {
                let v = eval_expr(env, scopes, value).await?;
                env.check_value_size(&v, *span)?;
                scopes
                    .assign(name, v)
                    .map_err(|m| span.format_diagnostic(&env.source, &m))?;
                Ok(ControlFlow::Next(CodeActValue::Null))
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
                ..
            } => {
                let c = eval_expr(env, scopes, cond).await?;
                if c.is_truthy() {
                    eval_block(env, scopes, then_body, true).await
                } else if let Some(eb) = else_body {
                    eval_block(env, scopes, eb, true).await
                } else {
                    Ok(ControlFlow::Next(CodeActValue::Null))
                }
            }
            Stmt::For {
                item_var,
                index_var,
                iterable,
                body,
                span,
            } => {
                let iter_val = eval_expr(env, scopes, iterable).await?;
                let items = extract_iterable(&iter_val)
                    .map_err(|m| span.format_diagnostic(&env.source, &m))?;
                if items.len() > env.budget.max_loop_iterations {
                    return Err(span.format_diagnostic(
                        &env.source,
                        &format!(
                            "loop length {} exceeds max_loop_iterations ({})",
                            items.len(),
                            env.budget.max_loop_iterations
                        ),
                    ));
                }
                let mut last = CodeActValue::Null;
                for (idx, elem) in items.into_iter().enumerate() {
                    env.gas.charge(2)?;
                    scopes.push_frame();
                    scopes.define(item_var.clone(), elem, false);
                    if let Some(iv) = index_var {
                        scopes.define(iv.clone(), CodeActValue::Int(idx as i64), false);
                    }
                    let flow = eval_block(env, scopes, body, false).await;
                    scopes.pop_frame();
                    match flow? {
                        ControlFlow::Next(v) => last = v,
                        ControlFlow::Return(v) => return Ok(ControlFlow::Return(v)),
                    }
                }
                Ok(ControlFlow::Next(last))
            }
            Stmt::ParallelFor {
                item_var,
                iterable,
                body,
                out_binding,
                span,
            } => {
                let iter_val = eval_expr(env, scopes, iterable).await?;
                let items = extract_iterable(&iter_val)
                    .map_err(|m| span.format_diagnostic(&env.source, &m))?;
                if items.len() > env.budget.max_loop_iterations {
                    return Err(span.format_diagnostic(&env.source, "parallel loop exceeds max_loop_iterations"));
                }

                let captured_globals = scopes.snapshot_all();
                let body_owned = body.clone();
                let var_owned = item_var.clone();
                let mut join_set = tokio::task::JoinSet::new();

                for (idx, elem) in items.into_iter().enumerate() {
                    let mut branch_env = env.clone();
                    branch_env.in_parallel = true;
                    let mut branch_globals = captured_globals.clone();
                    branch_globals.insert(var_owned.clone(), elem);
                    let stmts_cl = body_owned.clone();

                    join_set.spawn(async move {
                        let mut branch_scopes = ScopeStack::with_globals(branch_globals);
                        let res = eval_block(&branch_env, &mut branch_scopes, &stmts_cl, false).await?;
                        let val = match res {
                            ControlFlow::Next(v) | ControlFlow::Return(v) => v,
                        };
                        Ok::<(usize, CodeActValue), String>((idx, val))
                    });
                }

                let mut indexed_results = Vec::new();
                while let Some(joined) = join_set.join_next().await {
                    let pair = joined
                        .map_err(|e| format!("parallel branch task error: {e}"))??;
                    indexed_results.push(pair);
                }
                // Reassemble in deterministic input index order regardless of completion order!
                indexed_results.sort_by_key(|(idx, _)| *idx);
                let out_list = CodeActValue::list(
                    indexed_results.into_iter().map(|(_, v)| v).collect(),
                );
                env.check_value_size(&out_list, *span)?;
                if let Some(bind) = out_binding {
                    scopes.define(bind.clone(), out_list.clone(), false);
                    Ok(ControlFlow::Next(CodeActValue::Null))
                } else {
                    Ok(ControlFlow::Next(out_list))
                }
            }
            Stmt::TryCatch {
                try_body,
                err_var,
                catch_body,
                ..
            } => match eval_block(env, scopes, try_body, true).await {
                Ok(flow) => Ok(flow),
                Err(err_msg) => {
                    // Gas & timeout errors are non-catchable sandbox violations!
                    if err_msg.contains("gas budget exhausted") || err_msg.contains("timed out") {
                        return Err(err_msg);
                    }
                    scopes.push_frame();
                    scopes.define(err_var.clone(), CodeActValue::string(err_msg), false);
                    let recovered = eval_block(env, scopes, catch_body, false).await;
                    scopes.pop_frame();
                    recovered
                }
            },
            Stmt::Assert {
                cond,
                message,
                span,
            } => {
                let v = eval_expr(env, scopes, cond).await?;
                if !v.is_truthy() {
                    let detail = message
                        .as_deref()
                        .unwrap_or("assertion failed in CodeAct script");
                    return Err(span.format_diagnostic(&env.source, detail));
                }
                Ok(ControlFlow::Next(CodeActValue::Bool(true)))
            }
            Stmt::Return { value, .. } => {
                let v = match value {
                    Some(e) => eval_expr(env, scopes, e).await?,
                    None => CodeActValue::Null,
                };
                Ok(ControlFlow::Return(v))
            }
            Stmt::ExprStmt { expr, .. } => {
                let v = eval_expr(env, scopes, expr).await?;
                Ok(ControlFlow::Next(v))
            }
        }
    })
}

fn eval_expr<'a>(
    env: &'a InterpreterEnv,
    scopes: &'a mut ScopeStack,
    expr: &'a Expr,
) -> EvalExprFuture<'a> {
    Box::pin(async move {
        env.gas.charge(1)?;
        match expr {
            Expr::Null(_) => Ok(CodeActValue::Null),
            Expr::Bool(b, _) => Ok(CodeActValue::Bool(*b)),
            Expr::Int(i, _) => Ok(CodeActValue::Int(*i)),
            Expr::Float(f, _) => Ok(CodeActValue::Float(*f)),
            Expr::Str(s, _) => Ok(CodeActValue::string(s.clone())),
            Expr::Ident(name, span) => scopes
                .lookup(name)
                .ok_or_else(|| span.format_diagnostic(&env.source, &format!("undefined variable `{name}`"))),
            Expr::List(items, span) => {
                let mut vals = Vec::with_capacity(items.len());
                for item in items {
                    vals.push(eval_expr(env, scopes, item).await?);
                }
                let list = CodeActValue::list(vals);
                env.check_value_size(&list, *span)?;
                Ok(list)
            }
            Expr::Map(entries, span) => {
                let mut map = BTreeMap::new();
                for (k, v_expr) in entries {
                    map.insert(k.clone(), eval_expr(env, scopes, v_expr).await?);
                }
                let m = CodeActValue::map(map);
                env.check_value_size(&m, *span)?;
                Ok(m)
            }
            Expr::Member {
                target,
                field,
                optional,
                span,
            } => {
                let base = eval_expr(env, scopes, target).await?;
                match base {
                    CodeActValue::Map(m) => Ok(m.get(field).cloned().unwrap_or(CodeActValue::Null)),
                    CodeActValue::Null if *optional => Ok(CodeActValue::Null),
                    CodeActValue::Null => Err(span.format_diagnostic(
                        &env.source,
                        &format!("cannot read `.{field}` of null (use `?.{field}` for optional access)"),
                    )),
                    other => Err(span.format_diagnostic(
                        &env.source,
                        &format!("cannot access `.{field}` on {}", other.type_name()),
                    )),
                }
            }
            Expr::Index {
                target,
                index,
                span,
            } => {
                let base = eval_expr(env, scopes, target).await?;
                let idx = eval_expr(env, scopes, index).await?;
                match (&base, &idx) {
                    (CodeActValue::List(xs), CodeActValue::Int(i)) => {
                        let resolved = if *i < 0 { xs.len() as i64 + *i } else { *i };
                        if resolved < 0 {
                            Ok(CodeActValue::Null)
                        } else {
                            Ok(xs.get(resolved as usize).cloned().unwrap_or(CodeActValue::Null))
                        }
                    }
                    (CodeActValue::Map(m), CodeActValue::Str(k)) => {
                        Ok(m.get(k.as_ref()).cloned().unwrap_or(CodeActValue::Null))
                    }
                    _ => Err(span.format_diagnostic(
                        &env.source,
                        &format!("invalid index `{}` on {}", idx.type_name(), base.type_name()),
                    )),
                }
            }
            Expr::JsonPath { target, path, span } => {
                env.gas.charge(8)?;
                let base = eval_expr(env, scopes, target).await?;
                evaluate_jsonpath(&base, path)
                    .map_err(|m| span.format_diagnostic(&env.source, &m))
            }
            Expr::Unary { op, expr: inner, span } => {
                let v = eval_expr(env, scopes, inner).await?;
                match op {
                    UnaryOp::Not => Ok(CodeActValue::Bool(!v.is_truthy())),
                    UnaryOp::Neg => match v {
                        CodeActValue::Int(i) => Ok(CodeActValue::Int(i.wrapping_neg())),
                        CodeActValue::Float(f) => Ok(CodeActValue::Float(-f)),
                        _ => Err(span.format_diagnostic(&env.source, "unary `-` requires number")),
                    },
                }
            }
            Expr::Binary {
                op,
                left,
                right,
                span,
            } => eval_binary_op(env, scopes, *op, left, right, *span).await,
            Expr::Pipe { input, stage, span } => {
                let piped_val = eval_expr(env, scopes, input).await?;
                eval_pipe_stage(env, scopes, piped_val, stage, *span).await
            }
            Expr::Lambda { params, body, .. } => Ok(CodeActValue::Lambda(Arc::new(LambdaClosure {
                params: params.clone(),
                body: body.clone(),
                captured: scopes.snapshot_all(),
            }))),
            Expr::Call { callee, args, span } => {
                let mut evaluated_args = Vec::with_capacity(args.len());
                for a in args {
                    evaluated_args.push(eval_expr(env, scopes, a).await?);
                }
                dispatch_function_call(env, scopes, callee, evaluated_args, *span).await
            }
            Expr::ToolCall {
                tool_name,
                args,
                span,
            } => {
                env.gas.charge(25)?;
                let args_val = eval_expr(env, scopes, args).await?;
                let res = env
                    .tools
                    .invoke(tool_name, &args_val, env.in_parallel)
                    .await
                    .map_err(|m| span.format_diagnostic(&env.source, &m))?;
                env.check_value_size(&res, *span)?;
                Ok(res)
            }
            Expr::ParallelList { branches, span } => {
                let captured = scopes.snapshot_all();
                let mut join_set = tokio::task::JoinSet::new();
                for (idx, br_expr) in branches.iter().cloned().enumerate() {
                    let mut br_env = env.clone();
                    br_env.in_parallel = true;
                    let globals = captured.clone();
                    join_set.spawn(async move {
                        let mut br_scopes = ScopeStack::with_globals(globals);
                        let val = eval_expr(&br_env, &mut br_scopes, &br_expr).await?;
                        Ok::<(usize, CodeActValue), String>((idx, val))
                    });
                }
                let mut results = Vec::with_capacity(branches.len());
                while let Some(joined) = join_set.join_next().await {
                    let pair = joined.map_err(|e| format!("parallel task panic: {e}"))??;
                    results.push(pair);
                }
                results.sort_by_key(|(idx, _)| *idx);
                let list = CodeActValue::list(results.into_iter().map(|(_, v)| v).collect());
                env.check_value_size(&list, *span)?;
                Ok(list)
            }
        }
    })
}

async fn eval_binary_op(
    env: &InterpreterEnv,
    scopes: &mut ScopeStack,
    op: BinaryOp,
    left: &Expr,
    right: &Expr,
    span: SourceSpan,
) -> Result<CodeActValue, String> {
    if op == BinaryOp::And {
        let l = eval_expr(env, scopes, left).await?;
        if !l.is_truthy() {
            return Ok(CodeActValue::Bool(false));
        }
        return Ok(CodeActValue::Bool(eval_expr(env, scopes, right).await?.is_truthy()));
    }
    if op == BinaryOp::Or {
        let l = eval_expr(env, scopes, left).await?;
        if l.is_truthy() {
            return Ok(CodeActValue::Bool(true));
        }
        return Ok(CodeActValue::Bool(eval_expr(env, scopes, right).await?.is_truthy()));
    }
    if op == BinaryOp::NullCoalesce {
        let l = eval_expr(env, scopes, left).await?;
        if l != CodeActValue::Null {
            return Ok(l);
        }
        return eval_expr(env, scopes, right).await;
    }

    let lv = eval_expr(env, scopes, left).await?;
    let rv = eval_expr(env, scopes, right).await?;

    let out = match op {
        BinaryOp::Eq => CodeActValue::Bool(lv == rv),
        BinaryOp::Ne => CodeActValue::Bool(lv != rv),
        BinaryOp::Lt => cmp_values(&lv, &rv, span, &env.source, |o| o.is_lt())?,
        BinaryOp::Le => cmp_values(&lv, &rv, span, &env.source, |o| o.is_le())?,
        BinaryOp::Gt => cmp_values(&lv, &rv, span, &env.source, |o| o.is_gt())?,
        BinaryOp::Ge => cmp_values(&lv, &rv, span, &env.source, |o| o.is_ge())?,
        BinaryOp::Range => match (&lv, &rv) {
            (CodeActValue::Int(s), CodeActValue::Int(e)) => {
                let len = (*e - *s).max(0) as usize;
                if len > env.budget.max_loop_iterations {
                    return Err(span.format_diagnostic(&env.source, "range exceeds max_loop_iterations"));
                }
                env.gas.charge(len as u64)?;
                CodeActValue::list((*s..*e).map(CodeActValue::Int).collect())
            }
            _ => return Err(span.format_diagnostic(&env.source, "`..` range bounds must be integers")),
        },
        BinaryOp::Add => match (&lv, &rv) {
            (CodeActValue::Int(a), CodeActValue::Int(b)) => CodeActValue::Int(a.saturating_add(*b)),
            (CodeActValue::Str(a), b) => CodeActValue::string(format!("{a}{b}")),
            (a, CodeActValue::Str(b)) => CodeActValue::string(format!("{a}{b}")),
            (CodeActValue::List(a), CodeActValue::List(b)) => {
                let mut combined = Vec::with_capacity(a.len() + b.len());
                combined.extend(a.iter().cloned());
                combined.extend(b.iter().cloned());
                CodeActValue::list(combined)
            }
            _ if lv.as_f64().is_some() && rv.as_f64().is_some() => {
                CodeActValue::Float(lv.as_f64().unwrap_or(0.0) + rv.as_f64().unwrap_or(0.0))
            }
            _ => return Err(span.format_diagnostic(&env.source, "incompatible types for `+`")),
        },
        BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
            eval_numeric_arith(op, &lv, &rv, span, &env.source)?
        }
        BinaryOp::And | BinaryOp::Or | BinaryOp::NullCoalesce => unreachable!(),
    };
    env.check_value_size(&out, span)?;
    Ok(out)
}

fn eval_numeric_arith(
    op: BinaryOp,
    lv: &CodeActValue,
    rv: &CodeActValue,
    span: SourceSpan,
    src: &str,
) -> Result<CodeActValue, String> {
    if let (CodeActValue::Int(a), CodeActValue::Int(b)) = (lv, rv) {
        return match op {
            BinaryOp::Sub => Ok(CodeActValue::Int(a.saturating_sub(*b))),
            BinaryOp::Mul => Ok(CodeActValue::Int(a.saturating_mul(*b))),
            BinaryOp::Div => {
                if *b == 0 {
                    Err(span.format_diagnostic(src, "division by zero"))
                } else {
                    Ok(CodeActValue::Int(a / b))
                }
            }
            BinaryOp::Rem => {
                if *b == 0 {
                    Err(span.format_diagnostic(src, "modulo by zero"))
                } else {
                    Ok(CodeActValue::Int(a % b))
                }
            }
            _ => unreachable!(),
        };
    }
    let (Some(a), Some(b)) = (lv.as_f64(), rv.as_f64()) else {
        return Err(span.format_diagnostic(src, &format!("numeric operands required for `{op}`")));
    };
    if matches!(op, BinaryOp::Div | BinaryOp::Rem) && b == 0.0 {
        return Err(span.format_diagnostic(src, "floating-point division by zero"));
    }
    let res = match op {
        BinaryOp::Sub => a - b,
        BinaryOp::Mul => a * b,
        BinaryOp::Div => a / b,
        BinaryOp::Rem => a % b,
        _ => unreachable!(),
    };
    Ok(CodeActValue::Float(res))
}

fn cmp_values<F: FnOnce(std::cmp::Ordering) -> bool>(
    lv: &CodeActValue,
    rv: &CodeActValue,
    span: SourceSpan,
    src: &str,
    pred: F,
) -> Result<CodeActValue, String> {
    lv.compare_order(rv)
        .map(|o| CodeActValue::Bool(pred(o)))
        .ok_or_else(|| {
            span.format_diagnostic(
                src,
                &format!("cannot order-compare {} and {}", lv.type_name(), rv.type_name()),
            )
        })
}

async fn eval_pipe_stage(
    env: &InterpreterEnv,
    scopes: &mut ScopeStack,
    piped_val: CodeActValue,
    stage: &Expr,
    span: SourceSpan,
) -> Result<CodeActValue, String> {
    match stage {
        Expr::Call { callee, args, .. } => {
            let mut full_args = Vec::with_capacity(args.len() + 1);
            full_args.push(piped_val);
            for a in args {
                full_args.push(eval_expr(env, scopes, a).await?);
            }
            dispatch_function_call(env, scopes, callee, full_args, span).await
        }
        Expr::Ident(fn_name, _) => {
            dispatch_function_call(env, scopes, fn_name, vec![piped_val], span).await
        }
        Expr::Lambda { .. } => {
            let lam = eval_expr(env, scopes, stage).await?;
            invoke_closure(env, &lam, &[piped_val], span).await
        }
        _ => Err(span.format_diagnostic(&env.source, "right-hand side of `|>` must be a function or lambda")),
    }
}

async fn dispatch_function_call(
    env: &InterpreterEnv,
    scopes: &mut ScopeStack,
    callee: &str,
    args: Vec<CodeActValue>,
    span: SourceSpan,
) -> Result<CodeActValue, String> {
    if callee == "call_tool" {
        let Some(CodeActValue::Str(tname)) = args.first() else {
            return Err(span.format_diagnostic(&env.source, "`call_tool` arg #1 must be tool name string"));
        };
        let targs = args.get(1).cloned().unwrap_or(CodeActValue::Null);
        env.gas.charge(25)?;
        return env
            .tools
            .invoke(tname, &targs, env.in_parallel)
            .await
            .map_err(|m| span.format_diagnostic(&env.source, &m));
    }

    if matches!(
        callee,
        "map" | "filter" | "find" | "any" | "all" | "flat_map" | "sort_by" | "reduce"
    ) {
        return eval_higher_order(env, callee, &args, span).await;
    }

    if is_pure_stdlib_fn(callee) {
        let (val, extra_gas) = call_pure_stdlib(callee, &args)
            .map_err(|m| span.format_diagnostic(&env.source, &m))?;
        env.gas.charge(extra_gas)?;
        env.check_value_size(&val, span)?;
        return Ok(val);
    }

    if let Some(bound_fn) = scopes.lookup(callee) {
        return invoke_closure(env, &bound_fn, &args, span).await;
    }

    Err(span.format_diagnostic(&env.source, &format!("unknown function `{callee}`")))
}

async fn eval_higher_order(
    env: &InterpreterEnv,
    op: &str,
    args: &[CodeActValue],
    span: SourceSpan,
) -> Result<CodeActValue, String> {
    let Some(CodeActValue::List(xs)) = args.first() else {
        return Err(span.format_diagnostic(&env.source, &format!("`{op}` arg #1 must be a list")));
    };
    let Some(closure_val) = args.get(1) else {
        return Err(span.format_diagnostic(&env.source, &format!("`{op}` arg #2 must be a lambda")));
    };

    match op {
        "map" => {
            let mut out = Vec::with_capacity(xs.len());
            for (idx, item) in xs.iter().enumerate() {
                out.push(
                    invoke_closure(env, closure_val, &[item.clone(), CodeActValue::Int(idx as i64)], span).await?,
                );
            }
            let res = CodeActValue::list(out);
            env.check_value_size(&res, span)?;
            Ok(res)
        }
        "filter" => {
            let mut out = Vec::new();
            for (idx, item) in xs.iter().enumerate() {
                let keep = invoke_closure(env, closure_val, &[item.clone(), CodeActValue::Int(idx as i64)], span).await?;
                if keep.is_truthy() {
                    out.push(item.clone());
                }
            }
            Ok(CodeActValue::list(out))
        }
        "find" => {
            for (idx, item) in xs.iter().enumerate() {
                if invoke_closure(env, closure_val, &[item.clone(), CodeActValue::Int(idx as i64)], span)
                    .await?
                    .is_truthy()
                {
                    return Ok(item.clone());
                }
            }
            Ok(CodeActValue::Null)
        }
        "any" => {
            for item in xs.iter() {
                if invoke_closure(env, closure_val, std::slice::from_ref(item), span)
                    .await?
                    .is_truthy()
                {
                    return Ok(CodeActValue::Bool(true));
                }
            }
            Ok(CodeActValue::Bool(false))
        }
        "all" => {
            for item in xs.iter() {
                if !invoke_closure(env, closure_val, std::slice::from_ref(item), span)
                    .await?
                    .is_truthy()
                {
                    return Ok(CodeActValue::Bool(false));
                }
            }
            Ok(CodeActValue::Bool(true))
        }
        "flat_map" => {
            let mut out = Vec::new();
            for item in xs.iter() {
                let mapped = invoke_closure(env, closure_val, std::slice::from_ref(item), span).await?;
                if let CodeActValue::List(sub) = mapped {
                    out.extend(sub.iter().cloned());
                } else {
                    out.push(mapped);
                }
            }
            let res = CodeActValue::list(out);
            env.check_value_size(&res, span)?;
            Ok(res)
        }
        "sort_by" => {
            let mut keyed = Vec::with_capacity(xs.len());
            for item in xs.iter() {
                let key = invoke_closure(env, closure_val, std::slice::from_ref(item), span).await?;
                keyed.push((key, item.clone()));
            }
            keyed.sort_by(|a, b| a.0.compare_order(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            Ok(CodeActValue::list(keyed.into_iter().map(|(_, v)| v).collect()))
        }
        "reduce" => {
            let mut acc = args.get(2).cloned().unwrap_or(CodeActValue::Null);
            for item in xs.iter() {
                acc = invoke_closure(env, closure_val, &[acc, item.clone()], span).await?;
            }
            Ok(acc)
        }
        _ => unreachable!(),
    }
}

async fn invoke_closure(
    env: &InterpreterEnv,
    fn_val: &CodeActValue,
    args: &[CodeActValue],
    span: SourceSpan,
) -> Result<CodeActValue, String> {
    let CodeActValue::Lambda(closure) = fn_val else {
        return Err(span.format_diagnostic(
            &env.source,
            &format!("expected callable lambda, got {}", fn_val.type_name()),
        ));
    };
    if env.depth + 1 > env.budget.max_recursion_depth {
        return Err(span.format_diagnostic(&env.source, "maximum call recursion depth exceeded"));
    }
    env.gas.charge(3)?;
    let mut child_env = env.clone();
    child_env.depth += 1;

    let mut child_scopes = ScopeStack::with_globals(closure.captured.clone());
    child_scopes.push_frame();
    for (idx, param) in closure.params.iter().enumerate() {
        let bound = args.get(idx).cloned().unwrap_or(CodeActValue::Null);
        child_scopes.define(param.clone(), bound, false);
    }
    match eval_block(&child_env, &mut child_scopes, &closure.body, false).await? {
        ControlFlow::Next(v) | ControlFlow::Return(v) => Ok(v),
    }
}

fn extract_iterable(val: &CodeActValue) -> Result<Vec<CodeActValue>, String> {
    match val {
        CodeActValue::List(xs) => Ok(xs.as_ref().clone()),
        CodeActValue::Map(m) => Ok(m
            .iter()
            .map(|(k, v)| CodeActValue::list(vec![CodeActValue::string(k.clone()), v.clone()]))
            .collect()),
        other => Err(format!("cannot iterate over {}", other.type_name())),
    }
}
