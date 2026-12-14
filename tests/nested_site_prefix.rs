//! The certificate capture and restore trust at a nested last-argument call: the number of
//! operand registers the inner call leaves below it, read from the normalized source, and no
//! certificate for any other shape.

mod support;

use lua_resume::continuation::{
    FunctionKey, FunctionRef, FunctionShape, nested_site, nested_site_prefix,
};
use support::normalize_source;

/// The certificate at the first call site of `main`, whose body is `body` on line 2.
fn certificate(body: &str) -> Option<usize> {
    let source = format!("function main(a, thread, id, x, y, obj)\n{body}\nend\n");
    let block = normalize_source(source.as_bytes()).unwrap();
    let key = FunctionKey {
        line: 1,
        end_line: 3,
    };
    nested_site_prefix(&block, key, 1).map(std::num::NonZeroUsize::get)
}

#[test]
fn nested_last_argument_sites_count_the_callee_and_leading_arguments() {
    // A call statement whose leading argument is a user local, spilled before the inner call.
    assert_eq!(certificate("f(a, g())"), Some(2));
    // `select` and the literal 2.
    assert_eq!(certificate("return select(2, WaitMsg(thread))"), Some(2));
    // `__wakeup` and the parameter `id`.
    assert_eq!(certificate("return __wakeup(id, WaitWakeup())"), Some(2));
    // A field store is staged into a generated local; only the callee is below the inner call.
    assert_eq!(
        certificate("SynthResults.spill = terrain.GetHeight(SynthSleepThen(x, y))"),
        Some(1)
    );
    // A local initialized by the outer call.
    assert_eq!(certificate("local n = string.len(g())"), Some(1));
    // The normalizer lowers an outer method call to a plain call of a saved callee whose
    // leading argument is the saved receiver, so the layout is the one of a plain call.
    assert_eq!(certificate("return obj:m(g())"), Some(2));
}

#[test]
fn other_shapes_have_no_certificate() {
    for body in [
        // The inner call is inside a table constructor.
        "local t = {1, coroutine.yield(2)} return t",
        "return f({g()})",
        // An inner method call stays a method call.
        "return f(obj:m())",
        // The nested call is not the last argument.
        "return f(g(), 1)",
        // No nested call at all.
        "return f(a)",
        "f()",
    ] {
        assert_eq!(certificate(body), None, "{body}");
    }
}

#[test]
fn a_site_that_does_not_exist_has_no_certificate() {
    let block =
        normalize_source(b"function main(thread)\nreturn select(2, WaitMsg(thread))\nend\n")
            .unwrap();
    let key = FunctionKey {
        line: 1,
        end_line: 3,
    };
    assert_eq!(nested_site_prefix(&block, key, 7), None);
    let elsewhere = FunctionKey {
        line: 5,
        end_line: 9,
    };
    assert_eq!(nested_site_prefix(&block, elsewhere, 1), None);
}

/// The generated locals of the site named by the first call site of `main`.
fn operands(body: &str) -> Option<Vec<String>> {
    let source = format!("function main(a, thread, id, x, y, obj)\n{body}\nend\n");
    let block = normalize_source(source.as_bytes()).unwrap();
    let key = FunctionKey {
        line: 1,
        end_line: 3,
    };
    nested_site(&block, key, 1).map(|site| site.operands)
}

#[test]
fn the_certificate_names_the_generated_locals_the_continuation_reads() {
    // The literal 2 takes a register but has no local.
    assert_eq!(
        operands("return select(2, WaitMsg(thread))").unwrap(),
        ["__lr1"]
    );
    assert_eq!(
        operands("return __wakeup(id, WaitWakeup())").unwrap(),
        ["__lr1", "__lr2"]
    );
    assert_eq!(operands("return f(a)"), None);
}

// The certificate drops stack values, so it must be about the function that is running. Two
// functions that share their lines are not told apart by a shape, which the tree can only
// estimate, so neither of them is certified.

#[test]
fn functions_that_share_their_lines_have_no_certificate_even_with_a_shape() {
    let source = "function one(f) return f(1) end function two(f, g) return f(2, g()) end\n";
    let block = normalize_source(source.as_bytes()).unwrap();
    let key = FunctionKey {
        line: 1,
        end_line: 1,
    };
    assert_eq!(nested_site_prefix(&block, key, 1), None);
    let shaped = FunctionRef {
        key,
        shape: Some(FunctionShape {
            params: 2,
            vararg: false,
            upvalues: 0,
        }),
    };
    assert_eq!(nested_site_prefix(&block, shaped, 1), None);

    // The same function alone on its lines is certified.
    let alone = normalize_source(b"function two(f, g)\nreturn f(2, g())\nend\n").unwrap();
    let lines = FunctionKey {
        line: 1,
        end_line: 3,
    };
    assert_eq!(
        nested_site_prefix(&alone, lines, 1).map(std::num::NonZeroUsize::get),
        Some(2)
    );
}
