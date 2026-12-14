//! Durable runs are identical whichever execution tiers compile them.
//!
//! The differential suites (`tests/reg.rs`, `tests/kernels.rs`) compare one
//! tier against the stack interpreter on console output. This suite states
//! the same guarantee at the level durability depends on: the effect journal.
//! A run recorded under any [`TierPolicy`] must produce byte-identical journal
//! bytes, and a journal recorded under one policy must replay — and resume
//! from a suspension — under every other, with no divergence.
//!
//! Any new tier adds a field to `TierPolicy` and is covered here by
//! construction.

use chidori_js::compiler::{set_tier_policy, TierPolicy};
use chidori_js::replay::{DriveOutcome, ReplayRuntime};
use serde_json::{json, Value as Json};

const POLICIES: &[TierPolicy] = &[
    TierPolicy::ALL,
    TierPolicy::NONE,
    TierPolicy {
        kernels: true,
        registers: false,
    },
    TierPolicy {
        kernels: false,
        registers: true,
    },
];

const EFFECTS: &[&str] = &["fetchValue", "report"];

/// Agent-shaped bundles: pure compute of every flavor the tiers specialize
/// (numeric loops, calls, property access, closures, strings, exceptions,
/// the deterministic clock and PRNG) interleaved with host effects, so a
/// behavioral difference in any tier changes an effect's arguments.
const BUNDLES: &[&str] = &[
    // Numeric loop kernels feeding effect arguments.
    r#"
    function sum(n) { let s = 0; for (let i = 0; i < n; i++) { s += i * 2 % 7; } return s; }
    async function main() {
        const a = await fetchValue('a');
        let acc = 0;
        for (let i = 0; i < 40; i++) { acc += sum(a + i); }
        const b = await fetchValue('b' + acc);
        report(acc + b);
    }
    main();
    "#,
    // Calls, closures, objects with stable shapes, method dispatch.
    r#"
    function Point(x, y) { this.x = x; this.y = y; }
    Point.prototype.add = function (o) { return new Point(this.x + o.x, this.y + o.y); };
    function counter() { let n = 0; return function () { n += 1; return n; }; }
    async function main() {
        const next = counter();
        let p = new Point(0, 0);
        for (let i = 0; i < 200; i++) { p = p.add(new Point(next(), i & 3)); }
        const k = await fetchValue('k' + p.x);
        const rows = [];
        for (let i = 0; i < 50; i++) { rows.push({ id: i, v: (i * k) % 11, tag: 't' + (i % 4) }); }
        rows.sort(function (a, b) { return a.v - b.v || a.id - b.id; });
        const out = rows.filter(function (r) { return r.tag !== 't2'; }).map(function (r) { return r.id; }).join(',');
        await fetchValue(out);
        report(out.length + p.y);
    }
    main();
    "#,
    // Strings, exceptions through finally, enumeration order, and the
    // deterministic clock and PRNG (both tick on every read).
    r#"
    function risky(i) { if (i % 5 === 3) { throw new RangeError('bad ' + i); } return i * i; }
    async function main() {
        let log = '';
        for (let i = 0; i < 30; i++) {
            try { log += risky(i) + ';'; } catch (e) { log += e.name + ':' + e.message + ';'; } finally { log += '|'; }
        }
        const t0 = Date.now();
        const r = Math.random();
        const t1 = Date.now();
        const o = { b: 1, a: 2, 10: 'x', 2: 'y' };
        o.c = 3; delete o.b; o.b = 4;
        const keys = Object.keys(o).join('');
        const v = await fetchValue(log.length + ':' + (t1 - t0) + ':' + keys + ':' + (r < 1));
        let fib = [0, 1];
        for (let i = 2; i < 60; i++) { fib.push((fib[i - 1] + fib[i - 2]) % 1000003); }
        await fetchValue('f' + fib[59]);
        report(v + fib[30]);
    }
    main();
    "#,
    // A loop of effects with compute between each, as an agent loop runs.
    r#"
    function score(s) { let h = 7; for (let i = 0; i < s.length; i++) { h = (h * 31 + s.charCodeAt(i)) | 0; } return h; }
    async function main() {
        let state = 'seed';
        for (let step = 0; step < 12; step++) {
            const got = await fetchValue(state + ':' + score(state));
            state = state.slice(-6) + got + step;
        }
        report(score(state));
    }
    main();
    "#,
];

/// A handler whose answers depend only on the call's own arguments, so every
/// policy sees the same world. `suspend_at`: answer `None` on the n-th
/// `fetchValue` (1-based), which suspends the run there.
fn handler(
    seen: &mut Vec<(String, Json)>,
    suspend_at: Option<usize>,
) -> impl FnMut(&str, &Json) -> Option<Result<Json, String>> + '_ {
    let mut fetches = 0;
    move |name: &str, args: &Json| {
        if name == "fetchValue" {
            fetches += 1;
            if suspend_at == Some(fetches) {
                return None;
            }
            seen.push((name.to_string(), args.clone()));
            let key = args[0].to_string();
            return Some(Ok(json!(key.len() as i64 * 3 + fetches as i64)));
        }
        seen.push((name.to_string(), args.clone()));
        Some(Ok(Json::Null))
    }
}

struct Recorded {
    journal: Vec<u8>,
    effects: Vec<(String, Json)>,
    console: Vec<String>,
}

fn record(bundle: &str, policy: TierPolicy, suspend_at: Option<usize>) -> Recorded {
    let prev = set_tier_policy(policy);
    let mut rt = ReplayRuntime::record(bundle, EFFECTS);
    let mut effects = Vec::new();
    let outcome = rt.drive(&mut handler(&mut effects, suspend_at)).unwrap();
    match (suspend_at, &outcome) {
        (None, DriveOutcome::Completed) | (Some(_), DriveOutcome::Suspended { .. }) => {}
        _ => panic!("unexpected outcome under {policy:?}"),
    }
    let out = Recorded {
        journal: rt.journal_bytes(),
        console: rt.console().to_vec(),
        effects,
    };
    set_tier_policy(prev);
    out
}

#[test]
fn every_policy_records_the_same_journal() {
    for (i, bundle) in BUNDLES.iter().enumerate() {
        let reference = record(bundle, TierPolicy::NONE, None);
        assert!(!reference.effects.is_empty(), "bundle {i} performs effects");
        for &policy in POLICIES {
            let got = record(bundle, policy, None);
            assert_eq!(
                got.effects, reference.effects,
                "bundle {i}, effects under {policy:?}"
            );
            assert_eq!(
                got.console, reference.console,
                "bundle {i}, console under {policy:?}"
            );
            assert_eq!(
                got.journal, reference.journal,
                "bundle {i}, journal under {policy:?}"
            );
        }
    }
}

#[test]
fn a_journal_replays_under_every_other_policy() {
    for (i, bundle) in BUNDLES.iter().enumerate() {
        for &recorded_under in POLICIES {
            let rec = record(bundle, recorded_under, None);
            for &replayed_under in POLICIES {
                let prev = set_tier_policy(replayed_under);
                let mut rt = ReplayRuntime::restore(bundle, &rec.journal, EFFECTS).unwrap();
                let mut live = Vec::new();
                let outcome = rt.drive(&mut handler(&mut live, None)).unwrap();
                set_tier_policy(prev);
                let what = format!("bundle {i}, {recorded_under:?} -> {replayed_under:?}");
                assert!(matches!(outcome, DriveOutcome::Completed), "{what}");
                assert_eq!(rt.divergence(), None, "{what}");
                assert_eq!(rt.journal_bytes(), rec.journal, "{what}");
            }
        }
    }
}

#[test]
fn a_suspended_run_resumes_under_every_other_policy() {
    for (i, bundle) in BUNDLES.iter().enumerate() {
        // The whole run, uninterrupted, is the reference.
        let whole = record(bundle, TierPolicy::NONE, None);
        for &recorded_under in POLICIES {
            let partial = record(bundle, recorded_under, Some(2));
            for &resumed_under in POLICIES {
                let prev = set_tier_policy(resumed_under);
                let mut rt = ReplayRuntime::restore(bundle, &partial.journal, EFFECTS).unwrap();
                let mut live = Vec::new();
                // Resuming: the frontier fetch is the 1st the live handler
                // sees, and it must answer as the 2nd fetch did originally.
                let mut fetches = 1;
                let mut h = |name: &str, args: &Json| -> Option<Result<Json, String>> {
                    live.push((name.to_string(), args.clone()));
                    if name == "fetchValue" {
                        fetches += 1;
                        let key = args[0].to_string();
                        return Some(Ok(json!(key.len() as i64 * 3 + fetches as i64)));
                    }
                    Some(Ok(Json::Null))
                };
                let outcome = rt.drive(&mut h).unwrap();
                set_tier_policy(prev);
                let what = format!("bundle {i}, {recorded_under:?} -> {resumed_under:?}");
                assert!(matches!(outcome, DriveOutcome::Completed), "{what}");
                assert_eq!(rt.divergence(), None, "{what}");
                assert_eq!(rt.journal_bytes(), whole.journal, "{what}");
                assert_eq!(
                    live.last(),
                    whole.effects.last(),
                    "{what}: the final report matches the uninterrupted run"
                );
            }
        }
    }
}

/// The policy is not a no-op: it decides whether nested functions get a
/// register program, which is what the identity tests above rely on.
#[test]
fn the_policy_changes_what_is_compiled() {
    use chidori_js::bytecode::Const;
    use chidori_js::compiler::compile_script_cached;
    let src = "function f(a, b) { return a + b; } f(1, 2);";
    let has_register_program = |policy: TierPolicy| {
        let prev = set_tier_policy(policy);
        let proto = compile_script_cached(src).unwrap();
        set_tier_policy(prev);
        proto.consts.iter().any(|c| match c {
            Const::Func(f) => f.get().reg.is_some(),
            _ => false,
        })
    };
    assert!(has_register_program(TierPolicy::ALL));
    assert!(!has_register_program(TierPolicy::NONE));
    // Back under the default policy the cached, fully tiered proto is served.
    assert!(has_register_program(TierPolicy::ALL));
}
