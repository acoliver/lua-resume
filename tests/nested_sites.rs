//! A coroutine suspended inside the last argument of a call, such as
//! `return select(2, WaitMsg(thread))`, leaves the outer callee and the leading arguments in
//! unnamed registers below the inner call. With the trusted normalized sources, capture admits
//! those registers at the registered site, records that the inner call was the suspended one,
//! and a restore replaces only the inner call. Everything else stays refused.

// The differential runner of the host is not used here.
#[allow(dead_code)]
mod restore_support;

use lua_resume::capture::{
    Callee, CaptureError, Snapshot, ThreadData, Value as Saved, capture, capture_with_sources,
};
use lua_resume::continuation::Pending;
use lua_resume::restore::{Refusal, RestoreError, Sources, check_restore};
use mlua::{MultiValue, Thread, Value};
use restore_support::{Host, through_json};

/// Captures `thread` with the trusted sources of `host`, as a save through JSON would.
fn saved(host: &Host, thread: &Thread) -> Snapshot {
    let snapshot = capture_with_sources(
        &host.lua,
        &host.debug,
        thread,
        &host.permanents,
        &host.sources(),
    )
    .unwrap_or_else(|error| panic!("capture refused: {error}"));
    through_json(&snapshot)
}

/// What a resume returned, one entry per value so the arity is visible.
fn shown(values: &MultiValue) -> Vec<String> {
    values
        .iter()
        .map(|value| match value {
            Value::Nil => "nil".to_owned(),
            Value::Boolean(flag) => flag.to_string(),
            Value::Integer(number) => number.to_string(),
            Value::String(text) => format!("'{}'", text.to_string_lossy()),
            other => format!("{other:?}"),
        })
        .collect()
}

fn resume(thread: &Thread, args: impl mlua::IntoLuaMulti) -> Vec<String> {
    shown(&thread.resume::<MultiValue>(args).unwrap())
}

fn local<'a>(snapshot: &'a Snapshot, frame: usize, name: &str) -> &'a Saved {
    let found = snapshot.frames()[frame]
        .locals
        .iter()
        .find(|local| local.name == name)
        .unwrap_or_else(|| panic!("no local {name}"));
    &found.value
}

/// A host for `source` that has run `main` to its first yield.
fn started(source: &str, first: impl mlua::IntoLuaMulti) -> (Host, Thread) {
    let host = Host::new(source);
    let thread = host.start();
    thread.resume::<MultiValue>(first).unwrap();
    (host, thread)
}

// A call staged with its operands: the callee and the leading argument are copied below the
// inner call, and the user local `a` changes while the inner call runs.

const FROZEN_LOCAL: &str = "function f(a, b) result = a * 100 + b end
function main()
  local a = 41
  local function g()
    a = 99
    local b = coroutine.yield('g')
    return b
  end
  f(a, g())
  return result, a
end
";

#[test]
fn nested_statement_preserves_the_frozen_leading_local() {
    let (host, thread) = started(FROZEN_LOCAL, ());
    let snapshot = saved(&host, &thread);

    let frames = snapshot.frames();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].pending, Callee::Lua(frames[1].function.clone()));
    assert_eq!(frames[0].pending_position, Pending::Innermost);
    assert_eq!(local(&snapshot, 0, "a"), &Saved::Integer(99));
    assert_eq!(local(&snapshot, 0, "__lr2"), &Saved::Integer(41));
    assert!(
        frames[0]
            .locals
            .iter()
            .all(|local| !local.name.starts_with('(')),
        "a temporary was saved as a local"
    );

    let second = Host::new(FROZEN_LOCAL);
    let restored = second.restore(&snapshot).unwrap();
    assert_eq!(saved(&second, &restored), snapshot, "recapture");
    assert_eq!(resume(&restored, 3), ["4103", "99"]);
    assert_eq!(resume(&thread, 3), ["4103", "99"], "uninterrupted run");
}

// The inner call returns several values and `select` has to see all of them. Replacing the
// whole outer call instead of the inner one would hand `select` nothing to drop.

const WAIT_MSG: &str = "function WaitMsg(thread)
  local a, b, c, d = coroutine.yield(thread)
  return a, b, c, d
end
function main(thread) return select(2, WaitMsg(thread)) end
";

#[test]
fn select_return_resumes_waitmsg_with_all_results() {
    let (host, thread) = started(WAIT_MSG, "worker");
    let snapshot = saved(&host, &thread);
    assert_eq!(snapshot.frames()[0].pending_position, Pending::Innermost);

    let second = Host::new(WAIT_MSG);
    let restored = second.restore(&snapshot).unwrap();
    assert_eq!(saved(&second, &restored), snapshot, "recapture");
    let reply = (true, "msg", Value::Nil, 9);
    assert_eq!(resume(&restored, reply.clone()), ["'msg'", "nil", "9"]);
    assert_eq!(resume(&thread, reply), ["'msg'", "nil", "9"]);
}

// The inner call is a vararg function called with the frame's own varargs, so the frame holds
// the outer operands and the dead copies its vararg callee leaves. Both are counted, and the
// count must still match after a restore, where the continuation takes more fixed parameters.

const VARARG_PREFIX: &str = "function g(x, ...)
  local a, b = coroutine.yield(x, ...)
  return a, b
end
function main(...) return select(2, g('g', ...)) end
";

#[test]
fn nested_prefix_and_vararg_hidden_slots_are_counted_separately() {
    let (host, thread) = started(VARARG_PREFIX, (7, Value::Nil, "z"));
    let snapshot = saved(&host, &thread);
    let frames = snapshot.frames();
    assert_eq!(frames[0].pending_position, Pending::Innermost);
    let expected = vec![Saved::Integer(7), Saved::Nil, Saved::String(b"z".to_vec())];
    assert_eq!(frames[0].varargs, expected);
    assert_eq!(frames[1].varargs, expected);

    let second = Host::new(VARARG_PREFIX);
    let restored = second.restore(&snapshot).unwrap();
    assert_eq!(saved(&second, &restored), snapshot, "recapture");
    assert_eq!(resume(&restored, (true, "x")), ["'x'"]);
    assert_eq!(resume(&thread, (true, "x")), ["'x'"]);
}

// A native outer callee is a permanent. The saved copy names it, and the destination binds
// that name again; the global `f` is not read a second time.

const FIELD_STORE: &str = "function g()
  local v = coroutine.yield('g')
  return v
end
function main()
  local t = {}
  t.x = f(g())
  return t.x
end
";

/// A host for the field-store script whose permanent `host.f` adds `add` to its argument.
/// The global `f` is the same native when `trap` is false and a function that records its
/// call in the global `trap_ran` when it is true.
fn field_store_host(add: i64, trap: bool) -> Host {
    let mut host = Host::new(FIELD_STORE);
    let native = host
        .lua
        .create_function(move |_, value: i64| Ok(value + add))
        .unwrap();
    host.permanents
        .insert("host.f", Value::Function(native.clone()))
        .unwrap();
    let global = if trap {
        host.lua
            .create_function(|lua, _: MultiValue| {
                lua.globals().set("trap_ran", true)?;
                Ok(-1)
            })
            .unwrap()
    } else {
        native
    };
    host.lua.globals().set("f", global).unwrap();
    host
}

#[test]
fn nested_field_store_uses_the_fresh_permanent_binding() {
    let host = field_store_host(100, false);
    let thread = host.start();
    thread.resume::<MultiValue>(()).unwrap();
    let snapshot = saved(&host, &thread);
    assert_eq!(snapshot.frames()[0].pending_position, Pending::Innermost);
    assert_eq!(
        local(&snapshot, 0, "__lr1"),
        &Saved::Permanent("host.f".to_owned())
    );

    // The same binding behaves like the uninterrupted run.
    let same = field_store_host(100, false);
    let restored = same.restore(&snapshot).unwrap();
    assert_eq!(resume(&restored, 7), ["107"]);
    assert_eq!(resume(&thread, 7), ["107"], "uninterrupted run");

    // A fresh binding of the name runs; a different global `f` does not.
    let fresh = field_store_host(200, true);
    let restored = fresh.restore(&snapshot).unwrap();
    assert_eq!(saved(&fresh, &restored), snapshot, "recapture");
    assert_eq!(resume(&restored, 7), ["207"]);
    let ran: Value = fresh.lua.globals().get("trap_ran").unwrap();
    assert_eq!(ran, Value::Nil, "the global f ran");
}

// The inner call and the outer call can each be the protected one.

fn protected_source(body: &str) -> String {
    format!(
        "function g()
  local v = coroutine.yield('inner')
  return v
end
function worker(v)
  coroutine.yield('protected', v)
  error('bad', 0)
end
function handler(e) return 'handled:' .. e end
{body}
"
    )
}

#[test]
fn nested_sites_distinguish_inner_and_outer_protected_calls() {
    let variants = [
        ("pcall(worker, g())", "'bad'"),
        ("xpcall(worker, handler, g())", "'handled:bad'"),
    ];
    for (call, message) in variants {
        let source = protected_source(&format!(
            "function main()
  local ok, result = {call}
  return ok, result
end"
        ));
        let (host, thread) = started(&source, ());
        let first = saved(&host, &thread);
        let frames = first.frames();
        assert_eq!(frames.len(), 2, "{call}");
        assert_eq!(
            frames[0].pending,
            Callee::Lua(frames[1].function.clone()),
            "{call}"
        );
        assert_eq!(frames[0].pending_position, Pending::Innermost, "{call}");

        // The inner call returns 7; the protected worker then suspends in the outer call.
        let second = Host::new(&source);
        let restored = second.restore(&first).unwrap();
        assert_eq!(resume(&restored, 7), ["'protected'", "7"], "{call}");
        let again = saved(&second, &restored);
        let frames = again.frames();
        assert_eq!(frames[0].pending_position, Pending::Outermost, "{call}");
        match call {
            call if call.starts_with("pcall") => {
                assert_eq!(frames[0].pending, Callee::Native("pcall".to_owned()));
            }
            _ => assert!(matches!(frames[0].pending, Callee::Xpcall { .. })),
        }

        let third = Host::new(&source);
        let restored = third.restore(&again).unwrap();
        let expected = ["false".to_owned(), message.to_owned()];
        assert_eq!(resume(&restored, ()), expected, "{call}, restored twice");
    }
}

#[test]
fn a_protected_call_inside_select_is_the_inner_call() {
    let variants = [
        ("pcall(worker, 7)", "'bad'"),
        ("xpcall(worker, handler, 7)", "'handled:bad'"),
    ];
    for (call, message) in variants {
        let source = protected_source(&format!("function main() return select(2, {call}) end"));
        let (host, thread) = started(&source, ());
        let snapshot = saved(&host, &thread);
        let frames = snapshot.frames();
        assert_eq!(frames[0].pending_position, Pending::Innermost, "{call}");
        if call.starts_with("pcall") {
            assert_eq!(frames[0].pending, Callee::Native("pcall".to_owned()));
        } else {
            assert!(matches!(frames[0].pending, Callee::Xpcall { .. }), "{call}");
        }

        let second = Host::new(&source);
        let restored = second.restore(&snapshot).unwrap();
        assert_eq!(resume(&restored, ()), [message], "{call}");
    }
}

// What stays refused.

fn unnamed(error: &CaptureError, context: &str) {
    let CaptureError::Unnamed { path, name } = error else {
        panic!("{context}: unexpected {error}");
    };
    assert_eq!(name, "(temporary)", "{context}");
    assert!(
        path.starts_with("thread > level 1 > local `"),
        "{context}: {path}"
    );
}

const CONSTRUCTOR: &str = "function main() local t = {(coroutine.yield('field')), 3} return t end";

#[test]
fn a_pending_table_constructor_is_refused_without_sources() {
    let (host, thread) = started(CONSTRUCTOR, ());
    let error = capture(&host.lua, &host.debug, &thread, &host.permanents).unwrap_err();
    unnamed(&error, "plain capture");
}

#[test]
fn a_pending_table_constructor_is_refused_even_with_sources() {
    let (host, thread) = started(CONSTRUCTOR, ());
    let error = capture_with_sources(
        &host.lua,
        &host.debug,
        &thread,
        &host.permanents,
        &host.sources(),
    )
    .unwrap_err();
    unnamed(&error, "capture with sources");
}

const FORGED: &str = "function f() end
function main() local __lrs = 1 return f(42, coroutine.yield('g')) end";

const TRUSTED: &str = "function f() end
function main() return f(42, coroutine.yield('g')) end";

/// A host that registered the normalized `trusted` source as its chunk, then loaded the raw
/// chunk `raw` under the name `name`, which is not registered. Its global function `entry`
/// runs as a coroutine to its first yield.
fn raw_host(trusted: &str, (raw, name): (&str, &str), entry: &str) -> (Host, Thread) {
    let host = Host::new(trusted);
    host.lua.load(raw).set_name(name).exec().unwrap();
    let entry: mlua::Function = host.lua.globals().get(entry).unwrap();
    let thread = host.lua.create_thread(entry).unwrap();
    thread.resume::<MultiValue>(()).unwrap();
    (host, thread)
}

/// Captures with the trusted sources of `host` and expects the capture to be refused.
fn refused_with_sources(host: &Host, thread: &Thread) -> CaptureError {
    capture_with_sources(
        &host.lua,
        &host.debug,
        thread,
        &host.permanents,
        &host.sources(),
    )
    .unwrap_err()
}

#[test]
fn unregistered_nested_site_is_refused_without_sources() {
    let (host, thread) = raw_host(TRUSTED, (FORGED, "=forged.lua"), "main");
    let error = capture(&host.lua, &host.debug, &thread, &host.permanents).unwrap_err();
    unnamed(&error, "plain capture");
}

#[test]
fn unregistered_nested_site_does_not_authorize_a_suffix() {
    let (host, thread) = raw_host(TRUSTED, (FORGED, "=forged.lua"), "main");
    unnamed(
        &refused_with_sources(&host, &thread),
        "capture with sources",
    );
}

#[test]
fn raw_unnamed_stack_values_stay_refused_with_sources() {
    let raw = "function f() local t = {1, coroutine.yield(2)} return t end";
    let (host, thread) = raw_host("function trusted() end", (raw, "=temporary.lua"), "f");
    let error = capture_with_sources(
        &host.lua,
        &host.debug,
        &thread,
        &host.permanents,
        &Sources::new(),
    )
    .unwrap_err();
    unnamed(&error, "raw constructor");
}

// Two functions on the same lines are told apart by a shape the tree can only estimate: the
// constant `k` is inlined by Lua, so both loaded functions have one upvalue, but the tree
// counts `k` for the first. Resolving the certificate by shape would pick `other` for a wait
// in `main`, whose constructor keeps `select` and the new table below the yield.

const SHARED_LINES: &str = "local k <const> = 1
function main() local t = {select, coroutine.yield('a')} return t, k end function other() return select(2, coroutine.yield('b')) end
";

#[test]
fn functions_sharing_their_lines_are_never_certified() {
    let (host, thread) = started(SHARED_LINES, ());
    unnamed(&refused_with_sources(&host, &thread), "same lines");
}

// A save whose frame says it waits in the inner call has to hold what that call's continuation
// reads. Without the saved callee, `select` would be looked up as a global.

#[test]
fn an_inner_frame_without_a_saved_operand_is_refused_before_it_runs() {
    let (host, thread) = started(WAIT_MSG, "worker");
    let mut snapshot = saved(&host, &thread);
    let ThreadData::Suspended { frames } = &mut snapshot.threads[0] else {
        panic!("the thread is not suspended");
    };
    let before = frames[0].locals.len();
    frames[0].locals.retain(|local| local.name != "__lr1");
    assert_eq!(frames[0].locals.len(), before - 1, "no saved `__lr1`");

    let second = Host::new(WAIT_MSG);
    let error = second.restore(&snapshot).unwrap_err();
    let RestoreError::SourceChanged { reason, .. } = &error else {
        panic!("unexpected {error}");
    };
    assert!(reason.contains("`__lr1`"), "{reason}");
    let refusals = check_restore(
        &second.lua,
        &second.debug,
        &snapshot,
        &second.sources(),
        &second.permanents,
    );
    assert!(
        matches!(
            refusals.as_slice(),
            [Refusal {
                error: RestoreError::SourceChanged { .. },
                ..
            }]
        ),
        "{refusals:?}"
    );
}

// A frame that does not wait in a nested site cannot be restored as an inner frame.

#[test]
fn an_inner_position_at_a_single_call_site_is_refused() {
    let host = Host::new("function main() local x = coroutine.yield('a') return x end");
    let thread = host.start();
    thread.resume::<MultiValue>(()).unwrap();
    let mut snapshot = through_json(&host.capture(&thread));
    let ThreadData::Suspended { frames } = &mut snapshot.threads[0] else {
        panic!("the thread is not suspended");
    };
    assert_eq!(frames[0].pending_position, Pending::Outermost);
    frames[0].pending_position = Pending::Innermost;

    let second = Host::new("function main() local x = coroutine.yield('a') return x end");
    let error = second.restore(&snapshot).unwrap_err();
    assert!(
        matches!(error, RestoreError::SourceChanged { .. }),
        "{error}"
    );
    let refusals = check_restore(
        &second.lua,
        &second.debug,
        &snapshot,
        &second.sources(),
        &second.permanents,
    );
    assert!(
        matches!(
            refusals.as_slice(),
            [Refusal {
                error: RestoreError::SourceChanged { .. },
                ..
            }]
        ),
        "{refusals:?}"
    );
}

// The position is written only when it is not the default, so a save of an outermost frame
// has the bytes it had before the field existed.

#[test]
fn the_default_position_is_not_written() {
    let marker = ",\"pending_position\":\"Innermost\"";
    let (host, thread) = started(WAIT_MSG, "worker");
    let inner = serde_json::to_string(&saved(&host, &thread)).unwrap();
    assert_eq!(inner.matches(marker).count(), 1, "{inner}");

    // The same save without the field is what a frame at the default position writes.
    let old = inner.replace(marker, "");
    let parsed: Snapshot = serde_json::from_str(&old).unwrap();
    assert_eq!(parsed.frames()[0].pending_position, Pending::Outermost);
    assert_eq!(serde_json::to_string(&parsed).unwrap(), old);

    let plain = Host::new("function main() local x = coroutine.yield('a') return x end");
    let thread = plain.start();
    thread.resume::<MultiValue>(()).unwrap();
    let text = serde_json::to_string(&plain.capture(&thread)).unwrap();
    assert!(!text.contains("pending_position"), "{text}");
}

// A restored frame that waits in a protected call as the sole `return` must stay on the stack
// when the restore calls the protected function, or a later capture loses the frame that
// called it.

#[test]
fn a_sole_return_protected_call_keeps_its_frame_after_it_is_restored() {
    let variants = [
        ("pcall(worker, g())", "'bad'"),
        ("xpcall(worker, handler, g())", "'handled:bad'"),
    ];
    for (call, message) in variants {
        let source = protected_source(&format!("function main() return {call} end"));
        let (host, thread) = started(&source, ());
        let first = saved(&host, &thread);
        assert_eq!(
            first.frames()[0].pending_position,
            Pending::Innermost,
            "{call}"
        );

        // The inner call returns 7 and the protected worker suspends in the outer call.
        let second = Host::new(&source);
        let restored = second.restore(&first).unwrap();
        assert_eq!(resume(&restored, 7), ["'protected'", "7"], "{call}");
        let again = saved(&second, &restored);
        assert_eq!(
            again.frames()[0].pending_position,
            Pending::Outermost,
            "{call}"
        );

        // Restore that wait and capture it again before anything runs.
        let third = Host::new(&source);
        let restored = third.restore(&again).unwrap();
        assert_eq!(saved(&third, &restored), again, "{call}, recapture");
        let expected = ["false".to_owned(), message.to_owned()];
        assert_eq!(resume(&restored, ()), expected, "{call}, restored twice");
    }
}

// A nested site inside a numeric `for`: the loop's control slots sit below the site's operands,
// named `(for state)` by Lua, and the generated loop scaffolding is named too. Capture at the
// first iteration, restore, run to the next iteration, capture the restored thread there and
// restore again: each recapture equals the snapshot it came from, the site stays an inner wait,
// and the results match the uninterrupted thread. (Restored and uninterrupted captures are not
// compared with each other: a restored closure gets its own `_ENV` cell.)

// The running total is a local, so it travels with the snapshot (globals do not).
const LOOP: &str = "function mul(a, b) return a * b end
function g(i)
  local v = coroutine.yield(i)
  return v
end
function main(n)
  local total = 0
  for i = 1, n do
    total = total + mul(i, g(i))
  end
  return total
end
";

#[test]
fn a_nested_site_in_a_numeric_loop_round_trips_on_every_iteration() {
    let (host, thread) = started(LOOP, 3);
    let first = saved(&host, &thread);
    assert_eq!(first.frames()[0].pending_position, Pending::Innermost);

    let second = Host::new(LOOP);
    let restored = second.restore(&first).unwrap();
    assert_eq!(
        saved(&second, &restored),
        first,
        "recapture at the bootstrap"
    );

    // Second iteration, inside the restored continuation's own loop.
    assert_eq!(resume(&restored, 10), ["2"]);
    assert_eq!(resume(&thread, 10), ["2"]);
    let later = saved(&second, &restored);
    assert_eq!(later.frames()[0].pending_position, Pending::Innermost);
    assert_eq!(local(&later, 0, "i"), &Saved::Integer(2));
    assert_eq!(local(&later, 0, "total"), &Saved::Integer(10));

    let third = Host::new(LOOP);
    let again = third.restore(&later).unwrap();
    assert_eq!(
        saved(&third, &again),
        later,
        "recapture at a later iteration"
    );
    assert_eq!(resume(&again, 20), ["3"]);
    assert_eq!(resume(&again, 30), ["140"]);
    assert_eq!(resume(&thread, 20), ["3"]);
    assert_eq!(resume(&thread, 30), ["140"], "uninterrupted run");
}
