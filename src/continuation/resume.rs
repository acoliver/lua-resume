//! Rebuilding the blocks that enclose a call site so execution continues after it.

use super::ContinuationError;
use super::loops::{numeric_for, repeat_loop, while_loop};
use super::path::{Step, inner_blocks};
use super::site::{Pending, site_return, site_stat};
use super::snippet;
use crate::syntax::ast::{Block, Stat, StatKind};

/// A to-be-closed local in scope of the `return` that waits in its outermost call. Lua turns
/// `return f()` into a tail call, which replaces the continuation's frame with `f`'s. That is
/// right for a Lua function that tail called, but the frame is still there in the original when
/// the call is to a C function, such as `pcall`, which the restore wraps in a Lua function.
/// A to-be-closed variable in scope makes the compiler emit a plain call instead. Its value is
/// nil, so nothing is ever closed, and capture skips it like the other continuation locals.
const KEEP_FRAME: &str = "local __lr_keep <close> = nil";

/// The statements that finish `block`, entered at the step `steps[depth]`.
pub(super) fn resume_block(
    block: &Block,
    steps: &[Step],
    (depth, binds): (usize, &[Stat]),
    pending: Pending,
) -> Result<Block, ContinuationError> {
    let step = steps[depth];
    let mut ret = block.ret.clone();
    let mut entered = Vec::new();
    if depth + 1 < steps.len() {
        let container = &block.stats[step.index];
        entered.push(resume_container(container, steps, (depth, binds), pending)?);
    } else if step.index == block.stats.len() {
        let call = block.ret.as_ref().expect("the step names a return");
        entered.extend(binds.iter().cloned());
        if pending == Pending::Outermost {
            entered.extend(snippet(KEEP_FRAME));
        }
        ret = Some(site_return(call, pending)?);
    } else {
        entered.extend(binds.iter().cloned());
        entered.push(site_stat(&block.stats[step.index], pending)?);
    }
    check_labels(block, step.index)?;
    let mut stats = entered;
    if let Some(after) = block.stats.get(step.index + 1..) {
        stats.extend(after.iter().cloned());
    }
    Ok(Block { stats, ret })
}

/// Labels before `index` that a `goto` at or after it can still reach. The continuation does
/// not contain the statements before the call, so such a backward jump has no target.
fn check_labels(block: &Block, index: usize) -> Result<(), ContinuationError> {
    let labels: Vec<&str> = block.stats[..index]
        .iter()
        .filter_map(|stat| match &stat.kind {
            StatKind::Label(name) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let mut targets = Vec::new();
    for stat in block.stats.iter().skip(index) {
        gotos(stat, &mut targets);
    }
    if targets.iter().any(|target| labels.contains(target)) {
        return Err(ContinuationError::Unsupported(
            "a goto back to a label before the call",
        ));
    }
    Ok(())
}

fn gotos<'a>(stat: &'a Stat, out: &mut Vec<&'a str>) {
    if let StatKind::Goto(name) = &stat.kind {
        out.push(name);
    }
    for inner in inner_blocks(stat) {
        for stat in &inner.stats {
            gotos(stat, out);
        }
    }
}

fn resume_container(
    stat: &Stat,
    steps: &[Step],
    (depth, binds): (usize, &[Stat]),
    pending: Pending,
) -> Result<Stat, ContinuationError> {
    let next = (depth + 1, binds);
    let sub_block = resume_block;
    let kind = match &stat.kind {
        StatKind::Do(body) => StatKind::Do(sub_block(body, steps, next, pending)?),
        StatKind::If { arms, otherwise } => {
            let body = match arms.get(steps[depth].branch) {
                Some(arm) => &arm.body,
                None => otherwise.as_ref().expect("the step names an arm"),
            };
            StatKind::Do(sub_block(body, steps, next, pending)?)
        }
        StatKind::While { cond, body } => {
            let rest = sub_block(body, steps, next, pending)?;
            while_loop(cond, &rest, body, depth)
        }
        StatKind::Repeat { body, cond } => {
            let rest = sub_block(body, steps, next, pending)?;
            repeat_loop(cond, &rest, body, depth)
        }
        StatKind::NumericFor {
            var,
            limit,
            step,
            body,
            ..
        } => {
            let rest = sub_block(body, steps, next, pending)?;
            numeric_for(var, (limit, step.as_ref()), &rest, body, depth)?
        }
        _ => {
            return Err(ContinuationError::Unsupported(
                "a generic for loop that was not normalized",
            ));
        }
    };
    Ok(Stat {
        line: stat.line,
        kind,
    })
}
