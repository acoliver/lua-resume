//! Reading the frames of one suspended coroutine.

use std::collections::{HashMap, VecDeque};
use std::num::NonZeroUsize;

use mlua::{Thread, ThreadStatus};

use super::alias::Probe;
use super::debug::Info;
use super::path::Path;
use super::{
    Callee, CaptureError, Capturer, Frame, FunctionId, Local, Origin, Shape, ThreadData, Value,
};
use crate::continuation::{FunctionShape, Pending, nested_site_prefix};

const SITE: &str = crate::rewrite::SITE;
const CONTINUATION_PARAMS: usize = 3;
/// The name Lua gives the hidden registers of a `for` loop.
const FOR_STATE: &str = "(for state)";
/// The name Lua gives a stack slot above the active locals.
const TEMPORARY: &str = "(temporary)";

/// A local found on the stack: its index, name, value and path.
type Found = (i64, String, mlua::Value, Path);

/// What is expected on the stack of a frame besides its named locals.
struct Layout<'a> {
    /// The function the frame runs, which certifies nested sites.
    function: &'a FunctionId,
    /// The number of dead `(temporary)` slots the frame's vararg callee leaves above its
    /// locals.
    hidden: usize,
    /// The names of the locals a restored frame was built with.
    saved: Option<&'a [String]>,
}

/// The slots of a frame: its named locals and the `(temporary)` slots above them.
struct Stack {
    named: Vec<Found>,
    suffix: usize,
}

/// What reading a frame's stack found.
struct Read {
    locals: Vec<Local>,
    /// The stack index of each local.
    slots: Vec<i64>,
    site: Option<u32>,
    position: Pending,
}

/// Keeps, for each name the restored frame was built with, the last as many copies as the
/// frame declared, in the order of `saved`. A re-entered loop declares the loop variable and
/// body locals again, and the code that runs reads the copy declared last. Locals with other
/// names were declared by the original code after the restored site, such as the limit and
/// step of a later loop, and follow in stack order.
fn live_copies(found: Vec<Found>, saved: &[String]) -> Vec<Found> {
    let mut wanted: HashMap<&str, usize> = HashMap::new();
    for name in saved {
        *wanted.entry(name).or_default() += 1;
    }
    let mut queues: HashMap<String, VecDeque<Found>> = HashMap::new();
    let mut later = Vec::new();
    for entry in found.into_iter().rev() {
        let Some(&left) = wanted.get(entry.1.as_str()) else {
            later.push(entry);
            continue;
        };
        let queue = queues.entry(entry.1.clone()).or_default();
        if queue.len() < left {
            queue.push_front(entry);
        }
    }
    let mut kept: Vec<Found> = saved
        .iter()
        .filter_map(|name| queues.get_mut(name).and_then(VecDeque::pop_front))
        .collect();
    kept.extend(later.into_iter().rev());
    kept
}

/// Where the walk of a thread's frames stands between one level and the next.
struct Walk {
    /// What the frame at the next level waits in.
    callee: Callee,
    hidden: usize,
    /// Whether the previous level was a Lua frame, which a `pcall` needs inside it.
    inner_lua: bool,
    /// A `pcall` or `xpcall` seen whose enclosing Lua frame has not been reached.
    open: Option<Open>,
    /// Frames innermost first.
    frames: Vec<Frame>,
    probes: Vec<(i64, Vec<i64>)>,
}

/// A `pcall` or `xpcall` frame that must be enclosed by a Lua frame.
struct Open {
    path: String,
    name: String,
    /// Whether the function a restore built to call the inner frame in it may come next.
    protector_next: bool,
}

impl Capturer<'_> {
    /// The state of `thread`: its frames when suspended, `Dead` when finished.
    pub(super) fn thread_data(
        &mut self,
        thread: &Thread,
        path: &Path,
        root: bool,
    ) -> Result<ThreadData, CaptureError> {
        let state = match thread.status() {
            ThreadStatus::Resumable => return self.resumable(thread, path),
            ThreadStatus::Running => "running",
            ThreadStatus::Finished | ThreadStatus::Error if !root => return Ok(ThreadData::Dead),
            ThreadStatus::Finished => "finished",
            ThreadStatus::Error => "ended by an error",
        };
        Err(CaptureError::NotSuspended {
            path: path.render(),
            state,
        })
    }

    /// A suspended coroutine: its frames, or the function it starts with when it never ran.
    fn resumable(&mut self, thread: &Thread, path: &Path) -> Result<ThreadData, CaptureError> {
        let Some(top) = self.debug.level(thread, 0)? else {
            let function = self.debug.unstarted_function(thread)?.ok_or_else(|| {
                CaptureError::NotSuspended {
                    path: path.render(),
                    state: "finished",
                }
            })?;
            let place = path.child("function".to_owned());
            let function = self.value(&mlua::Value::Function(function), &place)?;
            return Ok(ThreadData::Unstarted { function });
        };
        self.frames(thread, path, &top).map(wrap)
    }

    /// Frames from the outermost call to the innermost Lua call; `top` is the innermost level.
    fn frames(
        &mut self,
        thread: &Thread,
        path: &Path,
        top: &Info,
    ) -> Result<Vec<Frame>, CaptureError> {
        let mut walk = Walk {
            callee: self.top_callee(top, path)?,
            hidden: 0,
            inner_lua: false,
            open: None,
            frames: Vec::new(),
            probes: Vec::new(),
        };
        let mut level = 1;
        while let Some(info) = self.debug.level(thread, level)? {
            let here = path.child(format!("level {level}"));
            self.walk_level((thread, level), &info, &mut walk, &here)?;
            level += 1;
        }
        if let Some(open) = walk.open {
            return Err(CaptureError::NativeFrame {
                path: open.path,
                name: open.name,
            });
        }
        walk.frames.reverse();
        self.add_probes(thread, walk.probes);
        Ok(walk.frames)
    }

    /// Reads one level of the stack: a Lua frame, a `pcall` or `xpcall` that encloses the
    /// frames walked so far, or the function a restore built to run a frame in one of them.
    fn walk_level(
        &mut self,
        (thread, level): (&Thread, i64),
        info: &Info,
        walk: &mut Walk,
        here: &Path,
    ) -> Result<(), CaptureError> {
        if info.what == "C" {
            let (name, callee) =
                self.protected_call((thread, level), info, walk.inner_lua, here)?;
            walk.callee = callee;
            walk.hidden = 0;
            walk.inner_lua = false;
            walk.open = Some(Open {
                path: here.render(),
                name,
                protector_next: true,
            });
            return Ok(());
        }
        let address = info.func.to_pointer().addr();
        if let Some(open) = walk.open.as_mut()
            && open.protector_next
            && self.protectors.contains(&address)
        {
            open.protector_next = false;
            return Ok(());
        }
        let origin = self.origins.get(&address).cloned();
        let pending = (walk.callee.clone(), walk.hidden);
        let (frame, slots) = self.frame((thread, level), info, origin.as_ref(), pending, here)?;
        walk.callee = Callee::Lua(frame.function.clone());
        walk.hidden = hidden_slots(info, origin.is_some(), &frame);
        walk.frames.push(frame);
        walk.probes.push((level, slots));
        walk.inner_lua = true;
        walk.open = None;
        Ok(())
    }

    /// The pending call of the frame outside the C frame `info`, which must be the host's
    /// `pcall` or `xpcall` called by a Lua frame. Its name is returned for the refusal that
    /// follows if no Lua frame calls it. An `xpcall` keeps its message handler, the second
    /// value on its C stack.
    fn protected_call(
        &mut self,
        (thread, level): (&Thread, i64),
        info: &Info,
        inner_lua: bool,
        here: &Path,
    ) -> Result<(String, Callee), CaptureError> {
        let refuse = || CaptureError::NativeFrame {
            path: here.render(),
            name: info.name.clone().unwrap_or_else(|| "?".to_owned()),
        };
        let address = info.func.to_pointer().addr();
        if !inner_lua || address == 0 {
            return Err(refuse());
        }
        if address == self.pcall_function {
            return Ok(("pcall".to_owned(), Callee::Native("pcall".to_owned())));
        }
        if address != self.xpcall_function {
            return Err(refuse());
        }
        let Some((_, handler)) = self.debug.local(thread, level, 2)? else {
            return Err(refuse());
        };
        let handler = self.value(&handler, &here.child("message handler".to_owned()))?;
        Ok(("xpcall".to_owned(), Callee::Xpcall { handler }))
    }

    /// The yielding function at the top of the stack, by name.
    fn top_callee(&self, top: &Info, path: &Path) -> Result<Callee, CaptureError> {
        let value = mlua::Value::Function(top.func.clone());
        let name = self
            .permanents
            .name_of(&value)
            .map(str::to_owned)
            .or_else(|| {
                (top.func.to_pointer().addr() == self.yield_function)
                    .then(|| "coroutine.yield".to_owned())
            });
        match name {
            Some(name) if top.what == "C" => Ok(Callee::Native(name)),
            _ => Err(CaptureError::NotYielding {
                path: path.render(),
                found: describe(top),
            }),
        }
    }

    fn frame(
        &mut self,
        (thread, level): (&Thread, i64),
        info: &Info,
        origin: Option<&Origin>,
        (pending, hidden): (Callee, usize),
        path: &Path,
    ) -> Result<(Frame, Vec<i64>), CaptureError> {
        let running = origin.map_or(&info.func, |origin| &origin.closure);
        let function = self.identify(&self.debug.function(running)?, path)?;
        let closure = self.closure(running, path)?;
        let layout = Layout {
            function: &function,
            hidden,
            saved: origin.map(|origin| origin.locals.as_slice()),
        };
        let read = self.locals((thread, level), &layout, path)?;
        let site = read.site.ok_or_else(|| CaptureError::NotNormalized {
            path: path.render(),
        })?;
        let varargs = if info.vararg {
            self.varargs(thread, level, path)?
        } else {
            Vec::new()
        };
        let frame = Frame {
            function,
            closure,
            site,
            line: origin.map_or(info.current_line, |origin| origin.line),
            tail_call: origin.map_or(info.tail_call, |origin| origin.tail_call),
            locals: read.locals,
            varargs,
            pending,
            pending_position: read.position,
            shared: Vec::new(),
        };
        Ok((frame, read.slots))
    }

    /// Queues the frames of `thread` (innermost first) for the search for shared locals.
    fn add_probes(&mut self, thread: &Thread, probes: Vec<(i64, Vec<i64>)>) {
        let thread_id = self
            .threads
            .get(&thread.to_pointer().addr())
            .copied()
            .unwrap_or(0);
        let count = probes.len();
        for (position, (level, slots)) in probes.into_iter().enumerate() {
            self.probes.push(Probe {
                thread: thread.clone(),
                thread_id,
                level,
                frame: count - 1 - position,
                slots,
            });
        }
    }

    /// The identity of a Lua function, checking that no different function shares it. The
    /// identity carries the function's shape, which restore uses to find it among functions
    /// that share its lines.
    pub(super) fn identify(
        &mut self,
        info: &Info,
        path: &Path,
    ) -> Result<FunctionId, CaptureError> {
        let id = self.identify_lines(info, path)?;
        let count = |value: i64| u32::try_from(value).unwrap_or(u32::MAX);
        Ok(FunctionId {
            shape: Some(FunctionShape {
                params: count(info.params),
                vararg: info.vararg,
                upvalues: count(info.upvalues),
            }),
            ..id
        })
    }

    fn identify_lines(&mut self, info: &Info, path: &Path) -> Result<FunctionId, CaptureError> {
        let unidentifiable = || CaptureError::Unidentifiable {
            path: path.render(),
        };
        let line = u32::try_from(info.line).map_err(|_| unidentifiable())?;
        let end_line = u32::try_from(info.end_line).map_err(|_| unidentifiable())?;
        if info.source == "=?" {
            return Err(unidentifiable());
        }
        let id = FunctionId {
            chunk: info.source.clone(),
            line,
            end_line,
            shape: None,
        };
        let shape = Shape {
            params: info.params,
            vararg: info.vararg,
            upvalues: info.upvalues,
            active_lines: info.active_lines.clone(),
        };
        match self.relocations.get(&id) {
            Some(Some(original)) => self.identify_moved(original.clone(), &shape),
            Some(None) => Err(CaptureError::Ambiguous {
                function: format!("{}:{line}-{end_line}", id.chunk),
            }),
            None => self.identify_plain(id, shape),
        }
    }

    fn identify_plain(&mut self, id: FunctionId, shape: Shape) -> Result<FunctionId, CaptureError> {
        match self.shapes.get(&id) {
            Some(known) if *known != shape => Err(CaptureError::Ambiguous {
                function: format!("{}:{}-{}", id.chunk, id.line, id.end_line),
            }),
            Some(_) => Ok(id),
            None => {
                self.shapes.insert(id.clone(), shape);
                Ok(id)
            }
        }
    }

    /// A function a continuation defined again on other lines. Its lines with code moved with
    /// it, so only the parameters and upvalue count are compared.
    fn identify_moved(&self, id: FunctionId, shape: &Shape) -> Result<FunctionId, CaptureError> {
        match self.shapes.get(&id) {
            Some(known)
                if (known.params, known.vararg, known.upvalues)
                    != (shape.params, shape.vararg, shape.upvalues) =>
            {
                Err(CaptureError::Ambiguous {
                    function: format!("{}:{}-{}", id.chunk, id.line, id.end_line),
                })
            }
            _ => Ok(id),
        }
    }

    /// The named locals of a frame, the stack index of each and the call the frame waits in.
    /// Unnamed slots are refused unless they are exactly the ones a call leaves above the
    /// locals, see [`Layout`]. The loop state Lua keeps for `for` is skipped because the
    /// normalized locals replace it. A restored frame's continuation declares its own copies
    /// of loop locals, so the live one is the last.
    fn locals(
        &mut self,
        (thread, level): (&Thread, i64),
        layout: &Layout<'_>,
        path: &Path,
    ) -> Result<Read, CaptureError> {
        let Stack { mut named, suffix } = self.scan((thread, level), layout.saved, path)?;
        if let Some(saved) = layout.saved {
            named = live_copies(named, saved);
        }
        let site = raw_site_of(&named);
        // Only a surplus beyond the dead vararg copies can need a certificate.
        let certified = site
            .filter(|_| suffix > layout.hidden)
            .and_then(|site| self.certified(layout.function, site));
        let position = position_of(suffix, layout.hidden, certified).ok_or_else(|| {
            if suffix < layout.hidden {
                CaptureError::Unnamed {
                    path: path.render(),
                    name: TEMPORARY.to_owned(),
                }
            } else {
                unnamed_temporary(path)
            }
        })?;
        let mut locals = Vec::new();
        let mut slots = Vec::new();
        for (index, name, value, here) in named {
            let value = self.value(&value, &here)?;
            locals.push(Local { name, value });
            slots.push(index);
        }
        Ok(Read {
            locals,
            slots,
            site,
            position,
        })
    }

    /// The named slots of a frame and the number of `(temporary)` slots above them. A
    /// temporary below a named slot, or any other unnamed slot, is refused.
    fn scan(
        &self,
        (thread, level): (&Thread, i64),
        saved: Option<&[String]>,
        path: &Path,
    ) -> Result<Stack, CaptureError> {
        let mut named = Vec::new();
        let mut suffix = 0;
        let mut index = 0;
        while let Some((name, value)) = self.debug.local(thread, level, index + 1)? {
            index += 1;
            if name == TEMPORARY {
                suffix += 1;
                continue;
            }
            if suffix > 0 {
                return Err(unnamed_temporary(path));
            }
            if name == FOR_STATE || (saved.is_some() && is_continuation_local(&name)) {
                continue;
            }
            let here = path.child(format!("local `{name}`"));
            if name.starts_with('(') {
                return Err(CaptureError::Unnamed {
                    path: here.render(),
                    name,
                });
            }
            self.refuse_to_be_closed(&value, &here)?;
            named.push((index, name, value, here));
        }
        Ok(Stack { named, suffix })
    }

    /// The number of operand registers the normalized source of `function` certifies at `site`
    /// below its inner call, if the host gave sources and the site is eligible.
    fn certified(&self, function: &FunctionId, site: u32) -> Option<NonZeroUsize> {
        let tree = self.sources?.get(&function.chunk)?;
        nested_site_prefix(tree, function.function_ref(), site)
    }

    fn varargs(
        &mut self,
        thread: &Thread,
        level: i64,
        path: &Path,
    ) -> Result<Vec<Value>, CaptureError> {
        let mut varargs = Vec::new();
        let mut index = 1;
        while let Some((_, value)) = self.debug.local(thread, level, -index)? {
            let here = path.child(format!("vararg {index}"));
            varargs.push(self.value(&value, &here)?);
            index += 1;
        }
        Ok(varargs)
    }

    /// Lua keeps no record of `<close>` that the debug library can read. A to-be-closed
    /// variable holds nil, false or a value with a `__close` metamethod, so a table with one is
    /// refused (userdata is refused unless it is a permanent).
    fn refuse_to_be_closed(&self, value: &mlua::Value, path: &Path) -> Result<(), CaptureError> {
        let closable = match value {
            mlua::Value::Table(table) => table.metatable().is_some_and(|meta| {
                meta.raw_get::<mlua::Value>("__close")
                    .is_ok_and(|m| !m.is_nil())
            }),
            _ => false,
        };
        if closable && self.permanents.name_of(value).is_none() {
            return Err(CaptureError::ToBeClosed {
                path: path.render(),
            });
        }
        Ok(())
    }
}

/// Locals a generated continuation declares besides the frame's saved locals: its parameters,
/// the guard that keeps a waiting `return` from becoming a tail call, and the first-iteration
/// flags and saved control values of re-entered loops.
fn is_continuation_local(name: &str) -> bool {
    matches!(name, "__lr_v" | "__lr_next" | "__lr_unpack" | "__lr_keep")
        || name.starts_with("__lr_first")
        || name.starts_with("__lr_var")
}

/// Lua copies a vararg function and its fixed parameters above the call's arguments, so the
/// caller's stack then shows the original function, parameters and varargs as temporaries.
/// They are dead copies; the callee's frame holds the live values. A continuation has the
/// three fixed parameters `__lr_v`, `__lr_next` and `__lr_unpack`.
fn hidden_slots(info: &Info, restored: bool, frame: &Frame) -> usize {
    if restored {
        1 + CONTINUATION_PARAMS + frame.varargs.len()
    } else if info.vararg {
        let params = usize::try_from(info.params).unwrap_or(0);
        1 + params + frame.varargs.len()
    } else {
        0
    }
}

fn wrap(frames: Vec<Frame>) -> ThreadData {
    ThreadData::Suspended { frames }
}

/// The call a frame waits in, from the number of `(temporary)` slots above its locals. The
/// `hidden` ones are dead copies a vararg callee leaves. Beyond them the frame has nothing
/// left to evaluate when it waits in the outermost call, and exactly the `certified` operand
/// registers when it waits in the inner call of a certified nested site. Any other count, a
/// maximum or a part of one, is not a layout anything vouches for.
fn position_of(suffix: usize, hidden: usize, certified: Option<NonZeroUsize>) -> Option<Pending> {
    match suffix.checked_sub(hidden)? {
        0 => Some(Pending::Outermost),
        extra if certified.is_some_and(|count| count.get() == extra) => Some(Pending::Innermost),
        _ => None,
    }
}

fn unnamed_temporary(path: &Path) -> CaptureError {
    CaptureError::Unnamed {
        path: path.child(format!("local `{TEMPORARY}`")).render(),
        name: TEMPORARY.to_owned(),
    }
}

/// The site number in the frame's `__lrs`, read from the stack before anything is saved.
fn raw_site_of(named: &[Found]) -> Option<u32> {
    named
        .iter()
        .find(|(_, name, _, _)| name == SITE)
        .and_then(|(_, _, value, _)| match value {
            mlua::Value::Integer(site) => u32::try_from(*site).ok(),
            _ => None,
        })
}

fn describe(info: &Info) -> String {
    match &info.name {
        Some(name) => format!("{} function `{name}`", info.what),
        None => format!("{} function", info.what),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn position(suffix: usize, hidden: usize, certified: usize) -> Option<Pending> {
        position_of(suffix, hidden, NonZeroUsize::new(certified))
    }

    #[test]
    fn only_the_vararg_copies_or_the_certified_count_beyond_them_is_accepted() {
        assert_eq!(position(0, 0, 0), Some(Pending::Outermost));
        assert_eq!(position(5, 5, 2), Some(Pending::Outermost));
        assert_eq!(position(2, 0, 2), Some(Pending::Innermost));
        assert_eq!(position(7, 5, 2), Some(Pending::Innermost));
        // Too few, too many, a sub-range of the surplus and an uncertified site.
        assert_eq!(position(4, 5, 2), None);
        assert_eq!(position(8, 5, 2), None);
        assert_eq!(position(6, 5, 2), None);
        assert_eq!(position(2, 0, 0), None);
    }
}
