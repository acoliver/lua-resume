//! Call statements whose pending inner call leaves a known number of operands on the stack.
//!
//! When a call is the last argument of another call, Lua has already put the outer callee and
//! the leading arguments in registers below the inner call. The normalizer spills the callee
//! and every leading argument that is not a literal into `__lrN` locals first, so at the
//! sites accepted here that layout is exact and every register holds a saved local or a
//! literal. A frame suspended in the inner call can then be saved without those registers and
//! rebuilt from the locals.

use std::num::NonZeroUsize;

use super::TEMP_PREFIX;
use super::walk::has_call;
use crate::syntax::ast::{Call, Expr, Return, Stat, StatKind};

/// The statement a call site stands at.
#[derive(Clone, Copy)]
pub(crate) enum SiteStatement<'a> {
    Stat(&'a Stat),
    Return(&'a Return),
}

/// What a certified site leaves below its inner call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Nested<'a> {
    /// The registers below the inner call: the outer callee and each leading argument.
    pub(crate) prefix: NonZeroUsize,
    /// The generated locals among them, in register order, which the continuation of the inner
    /// call reads to rebuild the registers. Literals are not listed.
    pub(crate) operands: Vec<&'a str>,
}

/// The registers the inner call leaves below it at `site`, when the statement has the one
/// shape this is proven for: a call statement, a sole `return` value, a `local` with one
/// initializer or an assignment of one value to a plain local of `locals`, whose value is a
/// call of a generated local whose last argument is the only other call. The leading arguments
/// must be generated locals or literals, and neither call may be a method call. Every
/// generated local must be one of `locals`, the locals in scope at the site.
pub(crate) fn nested_site<'a>(site: SiteStatement<'a>, locals: &[String]) -> Option<Nested<'a>> {
    let found = registers_below_inner_call(site_call(site, locals)?)?;
    let in_scope = found
        .operands
        .iter()
        .all(|name| locals.iter().any(|local| local == name));
    in_scope.then_some(found)
}

/// The call a statement of the supported forms evaluates.
fn site_call<'a>(site: SiteStatement<'a>, locals: &[String]) -> Option<&'a Call> {
    match site {
        SiteStatement::Return(ret) => single_call(&ret.values),
        SiteStatement::Stat(stat) => match &stat.kind {
            StatKind::Call(call) => Some(call.as_ref()),
            StatKind::Local { values, .. } => single_call(values),
            StatKind::Assign { targets, values } => match targets.as_slice() {
                [Expr::Name(target)] if locals.contains(target) => single_call(values),
                _ => None,
            },
            _ => None,
        },
    }
}

fn single_call(values: &[Expr]) -> Option<&Call> {
    match values {
        [Expr::Call(call)] => Some(call.as_ref()),
        _ => None,
    }
}

fn registers_below_inner_call(outer: &Call) -> Option<Nested<'_>> {
    if outer.method.is_some() || !is_generated_local(&outer.callee) {
        return None;
    }
    let (last, leading) = outer.args.split_last()?;
    let Expr::Call(inner) = last else {
        return None;
    };
    let call_free = !has_call(&inner.callee) && !inner.args.iter().any(has_call);
    if inner.method.is_some() || !call_free || !leading.iter().all(is_operand) {
        return None;
    }
    let operands = std::iter::once(&outer.callee)
        .chain(leading)
        .filter_map(generated_name)
        .collect();
    Some(Nested {
        prefix: NonZeroUsize::new(1 + leading.len())?,
        operands,
    })
}

/// The name of a local the rewrite adds to hold a spilled value, as `__lr1`; not `__lrs` or a
/// loop name.
fn generated_name(expr: &Expr) -> Option<&str> {
    let Expr::Name(name) = expr else {
        return None;
    };
    name.strip_prefix(TEMP_PREFIX)
        .filter(|rest| !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()))
        .map(|_| name.as_str())
}

fn is_generated_local(expr: &Expr) -> bool {
    generated_name(expr).is_some()
}

/// An argument that Lua loads into exactly one register without evaluating anything.
fn is_operand(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Nil | Expr::True | Expr::False | Expr::Number(_) | Expr::Str(_)
    ) || is_generated_local(expr)
}
