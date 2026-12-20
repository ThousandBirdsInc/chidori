//! Map and Set iteration is live over the collection's entry list: an entry
//! deleted before the iterator's position does not move the position past
//! an entry it has not visited yet, entries added during the walk are
//! visited, and a cleared collection is walked again from its first new
//! entry. The storage compacts on delete, so these pin that every walker —
//! the iterators, `forEach`, and the Set methods' internal walks — keeps
//! its place through a delete.

use chidori_js::Engine;

fn run(src: &str) -> String {
    let mut e = Engine::new();
    match e.eval(src) {
        Ok(v) => e.vm.to_string_lossy(&v),
        Err(err) => format!("ERR: {err}"),
    }
}

#[test]
fn deleting_the_current_entry_visits_every_entry() {
    assert_eq!(
        run(r#"
            const m = new Map([['a', 1], ['b', 2], ['c', 3], ['d', 4]]);
            const seen = [];
            for (const [k] of m) { seen.push(k); m.delete(k); }
            seen.join() + ' ' + m.size
        "#),
        "a,b,c,d 0"
    );
    assert_eq!(
        run(r#"
            const s = new Set([1, 2, 3, 4]);
            const seen = [];
            for (const k of s) { seen.push(k); if (k % 2) s.delete(k); }
            seen.join() + ' ' + [...s].join()
        "#),
        "1,2,3,4 2,4"
    );
    assert_eq!(
        run(r#"
            const s = new Set([1, 2, 3]);
            const seen = [];
            s.forEach(k => { seen.push(k); s.delete(k); });
            seen.join()
        "#),
        "1,2,3"
    );
    // A paused iterator keeps its place too.
    assert_eq!(
        run(r#"
            const m = new Map([[1, 1], [2, 2], [3, 3]]);
            const it = m.keys();
            it.next();
            m.delete(1);
            JSON.stringify([...it])
        "#),
        "[2,3]"
    );
}

#[test]
fn re_added_and_cleared_entries_are_visited_again() {
    // Deleting two visited entries and re-adding one must not skip `c`.
    for walk in [
        "for (const [k] of m) visit(k);",
        "m.forEach((v, k) => visit(k));",
    ] {
        let src = format!(
            r#"
            const m = new Map([['a', 1], ['b', 2], ['c', 3]]);
            const seen = [];
            let once = true;
            function visit(k) {{
                seen.push(k);
                if (k === 'b' && once) {{
                    once = false;
                    m.delete('a'); m.delete('b'); m.set('b', 0);
                }}
            }}
            {walk}
            seen.join()
            "#
        );
        assert_eq!(run(&src), "a,b,c,b", "{walk}");
    }
    assert_eq!(
        run(r#"
            const s = new Set([1, 2, 3]);
            const seen = [];
            for (const k of s) { seen.push(k); if (k === 1) { s.clear(); s.add(9); } }
            seen.join()
        "#),
        "1,9"
    );
}

#[test]
fn set_methods_keep_their_place_when_a_callback_deletes() {
    // `has` deletes the element being tested: the walk must still reach
    // every remaining element.
    assert_eq!(
        run(r#"
            const s = new Set([1, 2, 3, 4]);
            const other = { size: 4, has(k) { s.delete(k); return true; }, keys() { return [].values(); } };
            [...s.intersection(other)].join()
        "#),
        "1,2,3,4"
    );
}
