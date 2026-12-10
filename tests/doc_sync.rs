//! Doc tripwires: the FLOOR MAP anchors in `src/node.rs` must never rot,
//! the L1–L5 layer map must keep its headings, order and canonical
//! one-line tagline across the three public docs, and every module path
//! quoted in prose must exist on disk. README snippets are compiled by
//! `cargo test --doc` through a `#[cfg(doctest)]` hook in `src/lib.rs`, and
//! this file guards that hook, each fence's compile verdict and the absolute
//! asset hrefs the registry page needs. Measured latencies have exactly one
//! home — BENCHMARKS.md, pinned to the committed bench artifact; README and
//! the User Guide quote no numbers.
//!
//! Line numbers in comments die the day someone adds an import. Text tags
//! don't. If a refactor deletes or renames an anchor, this test goes red
//! and names the missing tag.
//!
//! Which of these checks are semantic oracles and which are drift
//! tripwires: docs/INVARIANTS.md, section 2, "Gate taxonomy".
//!
//! Twin audit note (compile-only doc-tests): the 6 `rust,no_run` fences
//! (`spawn_guarded`, `console_node`, `ErasedGuard`, `assert_no_anomalies`,
//! `wait_while_paused`, `LegalMove`) are guarded by REAL twins in the
//! integration suite: `supervisor.rs::spawn_guarded_*`,
//! `circuit_breaker.rs` + `stdin_digest.rs` (`console_node`),
//! `erased.rs` + `worker_lifecycle.rs` (`ErasedGuard`),
//! `diagnostics.rs` renderers, `conduit.rs` pause/resume,
//! `scoped_transactions.rs` (`LegalMove`). A change to those APIs must keep
//! both sides compiling — cargo does that per doc-fence; the twins prove the
//! behavior itself. `test_no_run_fences_match_header` keeps this list
//! honest.

/// Every anchor named in the FLOOR MAP header must exist exactly once in
/// the node source (header mention + one definition site = 2 hits).
#[test]
fn test_node_floor_map_anchors_exist() {
    let source = node_source();

    let required_anchors = [
        "// [ANCHOR: RECORDS]",
        "// [ANCHOR: BUILDER]",
        "// [ANCHOR: CANONICAL_ENTRY]",
        "// [ANCHOR: LOW_LEVEL_ENTRY]",
        "// [ANCHOR: ADMISSION_PHASE]",
        "// [ANCHOR: BREAKER_STATS]",
    ];

    for anchor in required_anchors {
        let hits = source.matches(anchor).count();
        assert!(
            hits == 2,
            "TRIPWIRE FIRED: anchor '{anchor}' found {hits} times in src/node.rs \
             (want exactly 2: header index + definition site). \
             Update the FLOOR MAP.",
        );
    }
}

/// Every low-level entry must carry the Canonical Indirection Warning pointing at the
/// canonical worker entry. A newcomer hovering over `enter` in an IDE must
/// see "prefer arm_probe_auto" before invoking low-level primitives.
#[test]
fn test_low_level_entries_point_at_canonical() {
    let source = node_source();

    const LOW_LEVEL_METHODS: &[&str] = &[
        "pub fn enter<F: FnOnce()>(",
        "pub fn enter_with_priority<F: FnOnce()>(",
        "pub fn enter_with_generation<F: FnOnce()>(",
        "pub fn arm_probe<F: FnOnce() + Send + 'static>(",
        "pub fn enter_auto<F: FnOnce()>(",
        "pub fn enter_checked_auto<P, V, F: FnOnce()>(",
        "pub fn enter_checked<P, V, F: FnOnce()>(",
        "pub fn arm_supervised_probe<F>(",
    ];

    let warning = "prefer the canonical [`Self::arm_probe_auto`]";

    for method in LOW_LEVEL_METHODS {
        let pos = source
            .find(method)
            .unwrap_or_else(|| panic!("Method {method} not found in src/node.rs"));
        let doc_window = &source[pos.saturating_sub(2500)..pos];
        assert!(
            doc_window.contains(warning),
            "Method {method} is missing the Canonical Indirection Warning banner"
        );
    }

    // `arm_probe_auto` is the canonical target and must NOT carry the redirection itself.
    let canonical_pos = source
        .find("pub fn arm_probe_auto<")
        .expect("Canonical entry missing");
    let canonical_doc = &source[canonical_pos.saturating_sub(600)..canonical_pos];

    assert!(
        !canonical_doc.contains(warning),
        "Canonical entry must not carry a redirection warning to itself"
    );

    // The canonical entry advertises itself with the canonical header.
    assert!(
        source.contains("# 🟢 CANONICAL APPLICATION ENTRY"),
        "TRIPWIRE FIRED: canonical header missing from arm_probe_auto.",
    );
}

/// The erased-guard bulkhead boundary must stay documented: the erased PROBE
/// path releases its slot at admission, so `max_in_flight` bounds admissions,
/// not live erased transactions — a ceiling over live transactions belongs to
/// `enter_erased_auto`.
///
/// Home of the statement: `docs/USER_GUIDE.md` (Layer 2, "Scope correction")
/// and the `arm_probe_auto` doc comment — NOT the README. On 2026-10-27 the
/// owner had the six-line caveat deleted from the README's guarantee list,
/// where it read as a legal disclaimer at the end of the wins; the pin moved
/// with the text instead of being dropped, so the correction is still guarded.
///
/// On 2026-12-03 the README's `### Bulkhead Scope` section went the same way:
/// the README is a showcase, and the scope law belongs where a reader who
/// looks up `arm_probe_auto` actually is — the API doc, plus the guide it
/// names. This tripwire now holds the law in those two homes AND keeps the
/// internals out of the README.
#[test]
fn test_erased_probe_bulkhead_scope_stays_documented() {
    let guide = std::fs::read_to_string("docs/USER_GUIDE.md")
        .expect("Failed to read docs/USER_GUIDE.md for bulkhead-scope audit");
    assert!(
        guide.contains("not a lease on the slot for the worker's lifetime"),
        "TRIPWIRE FIRED: the User Guide lost the erased-path 'Scope correction' \
         — `max_in_flight` on the erased probe path bounds admissions, and a \
         reader must still be told that."
    );
    assert!(
        guide.contains("serialize two live erased workers"),
        "TRIPWIRE FIRED: the User Guide's bulkhead-scope correction lost its \
         boundary statement."
    );
    assert!(
        guide.contains("enter_erased_auto"),
        "TRIPWIRE FIRED: the User Guide stopped naming the HOLDING entry \
         (`enter_erased_auto`) as the ceiling over live transactions."
    );
    assert!(
        guide.contains("### The iron law: the worker takes the slot"),
        "TRIPWIRE FIRED: the User Guide lost the heading the API doc names for \
         the scope law — the pointer would dangle."
    );
    let source = node_source();
    let pos = source
        .find("pub fn arm_probe_auto<")
        .expect("Canonical entry missing");
    let doc_window = &source[pos.saturating_sub(1200)..pos];
    assert!(
        doc_window.contains("Bulkhead scope"),
        "TRIPWIRE FIRED: arm_probe_auto doc lost the bulkhead-scope note."
    );
    assert!(
        doc_window.contains("docs/USER_GUIDE.md"),
        "TRIPWIRE FIRED: arm_probe_auto doc must point at the scope law in \
         the User Guide — the README no longer carries that section."
    );
    let readme = std::fs::read_to_string("README.md")
        .expect("Failed to read README.md for bulkhead-scope audit");
    assert!(
        !readme.contains("### Bulkhead Scope"),
        "TRIPWIRE FIRED: README carries the 'Bulkhead Scope' section again — the \
         scope law lives in the API doc of `arm_probe_auto` and in the User \
         Guide; the README is a showcase, not the manual."
    );
}

/// The README carried a *Platform boundary — what the crate cannot see* page
/// that enumerated a secure desktop, a removed low-level hook, a button left
/// held and the counters nobody sampled. A page that lists what a library does
/// not do sells absence as a feature: the contract is the reaction the crate
/// builds (rollback body, its budget, the outside poller, the ranked teardown),
/// not the platform state it never touches. The page is gone and this tripwire
/// keeps the frame from returning in any spelling.
#[test]
fn test_readme_does_not_advertise_what_the_crate_cannot_see() {
    let readme = read_doc("README.md");
    assert!(
        readme.len() > 8_000 && readme.contains("## When to use / when not"),
        "TRIPWIRE FIRED: README.md is not the document this scan expects — a \
         truncated or replaced file cannot pass by having nothing to find"
    );

    let lower = readme.to_lowercase();
    for phrase in [
        "platform boundary",
        "what the crate cannot see",
        "what the crate can't see",
        "platform monitor",
        "blind spot",
    ] {
        assert!(
            !lower.contains(phrase),
            "TRIPWIRE FIRED: README.md carries `{phrase}` — the README does not \
             enumerate what the crate cannot do. State the guarantee the crate \
             provides; platform edges belong to the application and to its own \
             documentation"
        );
    }
    for token in [
        "OpenInputDesktop",
        "SetWindowsHookEx",
        "SendInput",
        "mouse_event",
    ] {
        assert!(
            !readme.contains(token),
            "TRIPWIRE FIRED: README.md names `{token}` — that API appears only in \
             a page about what this crate does not call. The README describes the \
             reaction the crate owns, not the OS calls it leaves to the caller"
        );
    }
}

/// Rollback re-entrancy must be documented as MEASURED behavior, not as the
/// old folklore.
///
/// The guide used to forbid calling back into the node from a rollback with
/// the reason "(that deadlocks)". Probes and `tests/rollback_guardrails.rs`
/// (2026-10-27) say otherwise: rollback bodies run outside the node lock
/// (Invariant 6, open-call), so re-entry returns — `BulkheadFull` when the
/// node is full because the rolling-back guard still holds its slot,
/// `Poll::Pending` on the async path, granted on the erased path. A law that
/// names the wrong failure sends responders hunting for a deadlock that
/// cannot happen while the real wedge (a re-taken FOREIGN mutex) stays
/// invisible. This oracle pins the corrected wording and bans the myth.
#[test]
fn test_rollback_reentry_law_matches_the_code() {
    let guide = std::fs::read_to_string("docs/USER_GUIDE.md")
        .expect("Failed to read docs/USER_GUIDE.md for rollback re-entrancy audit");
    let at = guide
        .find("**Re-entrancy is allowed, not free:**")
        .expect("TRIPWIRE FIRED: docs/USER_GUIDE.md lost the rollback re-entrancy rule");
    let rule = guide[at..guide[at..]
        .find("\n4. ")
        .map(|n| at + n)
        .unwrap_or(guide.len())]
        .to_owned();
    for token in [
        "does **not** deadlock",
        "BulkheadFull",
        "holds its slot until it returns",
        "Poll::Pending",
        "re-locking a mutex",
        "arm_probe_auto",
    ] {
        assert!(
            rule.contains(token),
            "TRIPWIRE FIRED: the rollback re-entrancy rule lost `{token}` — the \
             measured behavior is: sync refuses at capacity, async parks, erased \
             is granted, and the slot is held for the whole body. Rule reads: {rule}"
        );
    }
    let deadlocks_myth = rule.to_lowercase().contains("that deadlocks")
        || rule.to_lowercase().contains("(deadlocks)");
    assert!(
        !deadlocks_myth,
        "TRIPWIRE FIRED: the rollback re-entrancy rule is back to claiming a \
         deadlock. Measured 2026-10-27 in tests/rollback_guardrails.rs: it does \
         not deadlock."
    );

    let invariants = std::fs::read_to_string("docs/INVARIANTS.md")
        .expect("Failed to read docs/INVARIANTS.md for rollback re-entrancy audit");
    let at = invariants
        .find("### Invariant 6:")
        .expect("Invariant 6 heading missing from docs/INVARIANTS.md");
    let window = &invariants[at..invariants.len().min(at + 1600)];
    assert!(
        window.contains("ROLLBACK bodies"),
        "TRIPWIRE FIRED: Invariant 6 no longer states that rollback call sites \
         run with the ledger released — that is the reason re-entry returns."
    );
    assert!(
        window.contains("FOREIGN mutex"),
        "TRIPWIRE FIRED: Invariant 6 lost the honest limit: a caller's re-taken \
         mutex still hangs, and no node counter sees it."
    );
}

/// The host-runtime laws are the part readers get wrong most often, and a
/// doc that drifts back to "snubber replaces Mutex" or "cancellation is a
/// free abort" would ship a false promise. The section must keep: the
/// cancelled future books `ImplicitDrop`, a blocking rollback has a budget
/// and an outside poller, Rayon's rollback runs after the join, and
/// `SafeLockExt` wraps the same lock instead of replacing it.
#[test]
fn test_host_runtime_laws_are_stated() {
    let guide = read_doc("docs/USER_GUIDE.md");
    let readme = read_doc("README.md");

    const HEADING: &str = "### 9. Host runtimes:";
    let start = guide
        .find(HEADING)
        .expect("TRIPWIRE FIRED: docs/USER_GUIDE.md lost the Host runtimes section");
    let after = start + HEADING.len();
    let end = guide[after..]
        .find("\n## ")
        .map(|n| after + n)
        .unwrap_or(guide.len());
    let section = &guide[start..end];

    for token in [
        "TrackedGuard",
        "FaultKind::ImplicitDrop",
        "checkpoint",
        "state_snapshot",
        "rollback_budget_ms",
        "snubber::watchdog::poll_rollback",
        "scoped",
        "has joined",
        "best-effort",
        "revalidate",
        "adds no dependency",
        "does not replace `Mutex`",
    ] {
        assert!(
            section.contains(token),
            "TRIPWIRE FIRED: the Host runtimes section no longer states `{token}` — \
             a cancelled await books ImplicitDrop, a blocking rollback is budgeted \
             and polled from outside, Rayon rolls back after the join, and \
             SafeLockExt keeps the same Mutex"
        );
    }

    for (name, doc) in [("README.md", &readme), ("docs/USER_GUIDE.md", &guide)] {
        assert!(
            doc.contains("does not replace `Mutex`"),
            "TRIPWIRE FIRED: {name} must keep the law that SafeLockExt is not a \
             lock implementation — it wraps the same std Mutex and counts recoveries"
        );
        assert!(
            !doc.contains("replaces `Mutex`"),
            "TRIPWIRE FIRED: {name} now claims SafeLockExt replaces Mutex — it does \
             not: same lock, counted poison recovery, data still needs revalidation"
        );
    }
}

/// The badge row is a set of working instruments, not decoration: exactly
/// five badges, each answering one landing-page question, each with a real
/// target — and no numeric test count. The `tests-N passed` pill was deleted
/// on 2026-10-27: a test count is a CI-log fact, it drifts the moment a test
/// is added, and it reads as self-praise beside the CI badge that already
/// proves the suite is green. `scripts/check_test_count.sh` guards the same
/// rule from the script side; this pins the row's shape.
#[test]
fn test_readme_badges_are_instruments() {
    let readme = read_doc("README.md");
    let badges: Vec<&str> = readme
        .lines()
        .filter(|line| line.starts_with("[!["))
        .collect();
    assert_eq!(
        badges.len(),
        5,
        "TRIPWIRE FIRED: the README badge row has {} badges, the row is five \
         instruments (GitHub, Crates.io, docs.rs, CI, license) — check the \
         links and the count",
        badges.len()
    );

    const TARGETS: [&str; 5] = [
        "](https://github.com/Ar3ss12/snubber)",
        "](https://crates.io/crates/snubber)",
        "](https://docs.rs/snubber)",
        "](https://github.com/Ar3ss12/snubber/actions/workflows/ci.yml)",
        "](#license)",
    ];
    for target in TARGETS {
        assert!(
            badges.iter().any(|badge| badge.contains(target)),
            "TRIPWIRE FIRED: no badge links to '{target}' — every badge must be \
             a teleport a reader can actually use from crates.io or docs.rs"
        );
    }

    for badge in &badges {
        assert!(
            !badge.contains("]()"),
            "TRIPWIRE FIRED: badge links nowhere: {badge}"
        );
        assert!(
            !badge.contains("tests-") && !badge.contains("%20passed"),
            "TRIPWIRE FIRED: the README publishes a test count again — the CI \
             badge already proves the suite is green: {badge}"
        );
    }
}

/// README.md is a doctest source: src/lib.rs folds it in behind
/// `#[cfg(doctest)]`, so `cargo test --doc` compiles its snippets against the
/// real API. This test guards the mechanism, not the prose — delete the hook
/// and every fence silently stops being checked.
#[test]
fn test_readme_is_wired_into_doctests() {
    let lib = read_doc("src/lib.rs");
    assert!(
        lib.contains("#[cfg(doctest)]") && lib.contains("include_str!(\"../README.md\")"),
        "TRIPWIRE FIRED: src/lib.rs lost the README doctest hook — README.md \
         snippets are no longer compiled by `cargo test --doc`"
    );
}

/// Every Rust fence in README.md carries a compile verdict: `no_run` proves it
/// compiles without executing, and `ignore` is allowed only for the hand-rolled
/// WITHOUT half — an illustrative pattern with no types behind it. A rust fence
/// with no modifier would run on every CI pass, so it fails here instead.
#[test]
fn test_readme_fences_have_a_compile_verdict() {
    let readme = read_doc("README.md");
    let lines: Vec<&str> = readme.lines().collect();
    let mut compiled = 0usize;
    let mut ignored_lines = Vec::new();
    let mut bare_lines = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let Some(info) = line.strip_prefix("```rust") else {
            continue;
        };
        if info.is_empty() {
            bare_lines.push(idx + 1);
        } else if info.contains("ignore") {
            ignored_lines.push(idx + 1);
        } else if info.contains("no_run") {
            compiled += 1;
        } else {
            bare_lines.push(idx + 1);
        }
    }

    assert!(
        bare_lines.is_empty(),
        "TRIPWIRE FIRED: README.md line(s) {bare_lines:?} open a Rust fence with \
         no compile verdict — mark it rust,no_run (or rust,ignore for prose \
         pseudo-code that must be registered below)"
    );
    assert_eq!(
        compiled, 3,
        "TRIPWIRE FIRED: expected 3 rust,no_run README fences (quick start, \
         WITH-delta, PipeDrain feed), found {compiled} — a snippet was added \
         or removed; update this pin and the README doctest inventory"
    );
    assert_eq!(
        ignored_lines.len(),
        1,
        "TRIPWIRE FIRED: {ignored_lines:?} rust,ignore README fences, expected \
         exactly 1 (the hand-rolled WITHOUT block). Every ignore is unproven \
         code; adding one is a decision, not a refactor artifact"
    );
    let body = lines[ignored_lines[0]];
    assert!(
        body.contains("WITHOUT snubber"),
        "TRIPWIRE FIRED: the ignored README fence is no longer the WITHOUT-half; \
         it must compile instead of being excused: {body}"
    );
}

/// `cargo package` excludes `assets/`, and crates.io / docs.rs render this file
/// with no repository tree behind it, so a relative image path is a broken
/// picture there. Absolute HTTPS href, and the local file must still exist for
/// the GitHub view.
#[test]
fn test_readme_assets_are_absolute() {
    for (idx, line) in read_doc("README.md").lines().enumerate() {
        let Some(rest) = line.split("src=\"").nth(1) else {
            continue;
        };
        let href = rest.split('"').next().unwrap_or("");
        assert!(
            href.starts_with("https://"),
            "TRIPWIRE FIRED: README.md line {} embeds '{href}' — the registry \
             page cannot resolve a relative asset; use the \
             raw.githubusercontent.com URL",
            idx + 1,
        );
        if let Some(path) =
            href.strip_prefix("https://raw.githubusercontent.com/Ar3ss12/snubber/main/")
        {
            assert!(
                std::path::Path::new(path).exists(),
                "TRIPWIRE FIRED: README.md line {} points at '{path}', which is \
                 not in the tree at the branch the URL names",
                idx + 1,
            );
        }
    }
}

/// The one true layer map. Every public document names each layer with the
/// same bytes; only the surrounding heading syntax differs per file.
const CANONICAL_LAYERS: [&str; 5] = [
    "Core RAII Guard",
    "Concurrency Bulkhead",
    "Runtime-Agnostic Async",
    "Process Supervisor",
    "Diagnostics & Health",
];

/// The one sentence that defines each layer. It must appear within the
/// layer's entry (heading, or two lines below it) in all three docs, so a
/// doc cannot silently describe a different contract. Bodies are free to
/// differ — this is the semantic anchor, not a byte lock.
const CANONICAL_TAGLINES: [&str; 5] = [
    "Rollback is structural: an admitted guard reverts unless it is committed.",
    "Admission is capped; the breaker fails fast instead of queueing.",
    "One parked waker per wait; any executor drives it, with no runtime dependency.",
    "The supervisor owns the child process; the drain classifies its wire frames.",
    "One 512-byte snapshot answers whether the system is healthy.",
];

/// The node module's source: `src/node.rs` plus every file under
/// `src/node/`.
///
/// The node is a module TREE now. A gate that reads only the root file
/// reads a surface the code does not have -- and a gate that cannot SEE
/// is not a gate.
fn node_source() -> String {
    let mut out = std::fs::read_to_string("src/node.rs")
        .unwrap_or_else(|_| panic!("missing source: src/node.rs"));
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir("src/node")
        .unwrap_or_else(|_| panic!("missing source: src/node/"))
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().map(|ext| ext == "rs").unwrap_or(false))
        .collect();
    files.sort();
    for path in files {
        out.push('\n');
        out.push_str(
            &std::fs::read_to_string(&path)
                .unwrap_or_else(|_| panic!("missing source: {}", path.display())),
        );
    }
    out
}

fn read_doc(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|err| panic!("cannot read {path}: {err}"))
}

/// Returns `(line index, line)` for the single line starting with `prefix`.
/// Zero hits or duplicates both name the doc and the expected heading.
fn find_layer_line<'a>(text: &'a str, prefix: &str, doc: &str) -> (usize, &'a str) {
    let mut hits = text
        .lines()
        .enumerate()
        .filter(|(_, line)| line.starts_with(prefix));
    let (index, line) = hits
        .next()
        .unwrap_or_else(|| panic!("{doc}: missing layer heading '{prefix}'"));
    let duplicates = hits.count();
    assert!(
        duplicates == 0,
        "TRIPWIRE FIRED: {doc}: layer heading '{prefix}' appears {} times",
        duplicates + 1
    );
    (index, line)
}

/// L1–L5 must keep their canonical name, order AND tagline in `src/lib.rs`,
/// `README.md` and `docs/USER_GUIDE.md`. Rename a layer or rewrite its
/// one-line contract in one file and this goes red on `cargo test`, not in a
/// reader's head months later.
#[test]
fn test_layer_map_is_identical_across_public_docs() {
    let lib = read_doc("src/lib.rs");
    let readme = read_doc("README.md");
    let guide = read_doc("docs/USER_GUIDE.md");

    let mut lib_order = Vec::new();
    let mut readme_order = Vec::new();
    let mut guide_order = Vec::new();

    for (offset, name) in CANONICAL_LAYERS.iter().enumerate() {
        let n = offset + 1;
        let tagline = CANONICAL_TAGLINES[offset];

        // src/lib.rs: `//! * **Layer N (feature qualifiers) — Name:** body`
        let lib_prefix = format!("//! * **Layer {n} ");
        let (index, line) = find_layer_line(&lib, &lib_prefix, "src/lib.rs");
        assert!(
            line.contains(&format!(" — {name}:**")),
            "TRIPWIRE FIRED: src/lib.rs Layer {n} must be named '{name}' \
             ('... — {name}:**'), found: {line}"
        );
        lib_order.push(index);

        // README.md: `  * **Layer N: Name:** body`
        let readme_prefix = format!("  * **Layer {n}: {name}:**");
        readme_order.push(find_layer_line(&readme, &readme_prefix, "README.md").0);

        // docs/USER_GUIDE.md: `## Layer N: Name (details)`
        let guide_prefix = format!("## Layer {n}: {name}");
        guide_order.push(find_layer_line(&guide, &guide_prefix, "docs/USER_GUIDE.md").0);

        for (doc, text, index) in [
            ("src/lib.rs", &lib, index),
            ("README.md", &readme, *readme_order.last().unwrap()),
            ("docs/USER_GUIDE.md", &guide, *guide_order.last().unwrap()),
        ] {
            let window: Vec<&str> = text.lines().skip(index).take(4).collect();
            assert!(
                window.iter().any(|l| l.contains(tagline)),
                "TRIPWIRE FIRED: {doc} Layer {n} must carry the canonical tagline \
                 {tagline:?} within four lines of its heading; found: {window:?}"
            );
        }
    }

    for (doc, order) in [
        ("src/lib.rs", &lib_order),
        ("README.md", &readme_order),
        ("docs/USER_GUIDE.md", &guide_order),
    ] {
        assert!(
            order.windows(2).all(|pair| pair[0] < pair[1]),
            "TRIPWIRE FIRED: {doc} lists layers out of L1–L5 order: {order:?}"
        );
    }
}

/// The quick-reference table at the end of docs/USER_GUIDE.md has a
/// `Layer` column that must agree with the chapter map of the same
/// guide: each row's layer is the guide chapter that owns the API plus
/// what the row requires (`core`/`alloc`/`std`/`cold`/`contended`).
/// This pins the corrected mappings so the column cannot rot back to
/// stale draft numbers (a row may gain detail, but never move chapters
/// silently).
#[test]
fn test_quick_ref_layer_column_matches_chapters() {
    let guide = read_doc("docs/USER_GUIDE.md");
    const HEADER: &str = "| Operation | Layer | Cost / Footprint | When to Use |";
    let header = guide
        .find(HEADER)
        .expect("quick-reference table header missing from docs/USER_GUIDE.md");
    let table: Vec<&str> = guide[header..]
        .lines()
        .skip(2) // header + separator
        .take_while(|line| line.starts_with('|'))
        .collect();

    let required: &[(&str, &str)] = &[
        ("`snub_check!(cond, reason)`", "1 / core"),
        ("classify_stall(wall, cpu, wb, cb)", "1.5 / core"),
        ("WorkerPulse::kick", "1.5 / core"),
        ("IsrBridge::try_push", "1.5 / core"),
        ("`SafeLockExt`", "1 / std"),
        ("`node.enter_auto` |", "2 / std"),
        ("gateway::<T>(cap)", "2 / std"),
        ("ClosurePolicy::new", "2 / alloc"),
        ("`TaskConduit` / `TaskHandle`", "2 / std"),
        ("ConflateSender::pair()", "4 / std"),
        ("ExecutionEnvelope::new(..)", "4 / std"),
        ("ExecutionEnvelope::pad_to_floor(us)", "4 / core"),
        ("ProfileHarness` + `HarnessReport", "4 / std"),
        ("node.note_memory_kb", "3 / std"),
        ("node.enter_async_auto` |", "3 / std"),
        ("guard.settle_async", "3 / std"),
        ("node.rollback_phase()", "1 / std"),
        ("node.rollback_budget_ms()", "1 / std"),
        ("node.builder(..).rollback_budget_ms(n)", "1 / std"),
        ("RollbackReentrancy::{Allow, Refuse}", "1 / std"),
        ("snubber::watchdog::poll_rollback_node(&node)", "1 / std"),
        (
            "snubber::watchdog::poll_rollback(&node, budget_ms)",
            "1 / std",
        ),
        ("Backpressure::jittered(pct, salt)", "2 / core"),
        ("AimdLimit::new(init, min, max, step, keep_pct)", "2 / core"),
        ("MemoryPolicy::new", "4 / std"),
        ("MemoryTrend<N>::sample(used_kb)", "4 / core"),
        ("HandleWatch<N>::sample(probe)", "4 / core"),
        ("Supervisor::run_supervised_guard_with_memory", "4 / std"),
        ("`Rotation::new(policy)`", "4 / std"),
        ("`Rotation::handoff(&drain, &mut clock)`", "4 / std"),
        ("Supervisor::spawn_successor", "4 / std"),
        ("`PipeDrain` + `ProcessToken`", "4 / std"),
        ("lane.attach", "4 / std"),
        ("DEFAULT_EOF_GRACE_MS` (250 ms)", "4 / std"),
        ("run_supervised_guard_with_grace(worker_flag", "4 / std"),
        ("`NodeSet` set", "5 / cold"),
        (
            "`RankedSet<CAP>::insert(RankedNode::<R>::new(node))",
            "5 / cold",
        ),
        (
            "FlightTape<N>::record_code(epoch, task_id, code)",
            "5 / core",
        ),
        (
            "write_triage(&mut out, &snubber::NodeLabel::new(node), &snap)",
            "5 / cold",
        ),
    ];

    for (prefix, want) in required {
        let mut hits = table.iter().filter(|line| line.contains(prefix));
        let row = hits
            .next()
            .unwrap_or_else(|| panic!("quick-reference row {prefix} missing"));
        assert!(
            hits.next().is_none(),
            "quick-reference row {prefix} appears more than once"
        );
        let layer = row
            .split(" | ")
            .nth(1)
            .unwrap_or_else(|| panic!("quick-reference row {prefix} has no Layer cell: {row}"));
        assert_eq!(
            layer, *want,
            "TRIPWIRE FIRED: quick-reference row {prefix} claims layer '{layer}', \
             the chapter map says '{want}' — fix the row or move the API"
        );
    }
}

/// Parses `[0-9]+(\.[0-9]+)?` at the start of `chars`.
/// Returns `(value, decimal count, chars consumed)`.
fn parse_leading_number(chars: &[char]) -> Option<(f64, u32, usize)> {
    let mut end = 0;
    while end < chars.len() && chars[end].is_ascii_digit() {
        end += 1;
    }
    if end == 0 {
        return None;
    }
    let mut consumed = end;
    let mut decimals = 0u32;
    let after = end + 1;
    if end < chars.len()
        && chars[end] == '.'
        && after < chars.len()
        && chars[after].is_ascii_digit()
    {
        consumed = after;
        while consumed < chars.len() && chars[consumed].is_ascii_digit() {
            consumed += 1;
        }
        decimals = (consumed - after) as u32;
    }
    let digits: String = chars[..consumed].iter().collect();
    digits
        .parse::<f64>()
        .ok()
        .map(|value| (value, decimals, consumed))
}

/// Reads an `ns` / `us` / `µs` unit at the head of `chars` (after optional
/// spaces) and returns `(is_microseconds, chars consumed including the
/// skipped spaces)`.
fn parse_unit(chars: &[char]) -> Option<(bool, usize)> {
    let mut rest = chars;
    let mut skipped = 0usize;
    while !rest.is_empty() && (rest[0] == ' ' || rest[0] == '\u{a0}') {
        rest = &rest[1..];
        skipped += 1;
    }
    if rest.starts_with(&['n', 's']) {
        Some((false, skipped + 2))
    } else if rest.starts_with(&['\u{b5}', 's']) || rest.starts_with(&['u', 's']) {
        Some((true, skipped + 2))
    } else {
        None
    }
}

/// One `~<number> <unit>` latency citation found in a doc.
struct Citation {
    value: f64,
    decimals: u32,
    micros: bool,
    raw: String,
    /// `Some(reason)` when the token is not a raw Criterion number:
    /// qualitative `~0`, or a derived per-frame / per-lane division.
    skip: Option<&'static str>,
}

/// Extracts every tilde citation from a doc. Derived forms are marked, not
/// dropped silently: the `~<number> ns/frame` and `~<number> ns per lane`
/// tokens are the same committed measurement divided by a stated
/// frame/lane count, and the all-zero token is a qualitative branch claim.
fn tilde_citations(text: &str) -> Vec<Citation> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '~' {
            i += 1;
            continue;
        }
        let Some((value, decimals, consumed)) = parse_leading_number(&chars[i + 1..]) else {
            i += 1;
            continue;
        };
        let unit_at = i + 1 + consumed;
        let Some((micros, unit_len)) = parse_unit(&chars[unit_at..]) else {
            i += 1;
            continue;
        };
        let end = unit_at + unit_len;
        let raw: String = chars[i..end].iter().collect();
        let window: String = chars[end..(end + 30).min(chars.len())].iter().collect();
        let skip = if raw.chars().filter(|c| c.is_ascii_digit()).all(|b| b == '0') {
            Some("qualitative ~0 claim")
        } else if window.contains("/frame") {
            Some("derived per-frame division")
        } else if window.contains("per lane") {
            Some("derived per-lane division")
        } else {
            None
        };
        out.push(Citation {
            value,
            decimals,
            micros,
            raw,
            skip,
        });
        i = end;
    }
    out
}

/// True when `c` is a faithful rounding or truncation of measurement `m`
/// (both in the citation's own unit). Only the citation's own decimal count
/// is tried: a one-decimal citation must NOT match a measurement whose
/// one-decimal rounding differs, even if their zero-decimal roundings
/// agree — decimal-agnostic matching would let a mis-scaled citation
/// sail through.
fn citation_matches(c: &Citation, m: f64, m_micros: bool) -> bool {
    let m = if c.micros == m_micros {
        m
    } else if c.micros {
        m / 1000.0
    } else {
        m * 1000.0
    };
    let scale = 10f64.powi(c.decimals as i32);
    let rounded = (m * scale + 0.5).floor() / scale;
    let truncated = (m * scale).trunc() / scale;
    (c.value - rounded).abs() < 1e-9 || (c.value - truncated).abs() < 1e-9
}

/// Committed measurements: `**<number> <unit>**` cells of the bench
/// evidence artifact (`(value, is_microseconds, raw)` per row).
fn artifact_measurements(text: &str) -> Vec<(f64, bool, String)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < chars.len() {
        if chars[i] != '*' || chars[i + 1] != '*' {
            i += 1;
            continue;
        }
        let start = i + 2;
        let Some((value, _decimals, consumed)) = parse_leading_number(&chars[start..]) else {
            i += 1;
            continue;
        };
        let Some((micros, unit_len)) = parse_unit(&chars[start + consumed..]) else {
            i += 1;
            continue;
        };
        let end = start + consumed + unit_len;
        if end + 1 < chars.len() && chars[end] == '*' && chars[end + 1] == '*' {
            out.push((value, micros, chars[start..end].iter().collect::<String>()));
            i = end + 2;
        } else {
            i += 1;
        }
    }
    out
}

/// The committed bench evidence the doc numbers are checked against. One
/// constant, two oracles: BENCHMARKS.md used to carry its own copy of the
/// path in prose and `doc_sync` carried it twice, so a refreshed snapshot
/// could be pointed at by one reader and missed by the other.
const BENCH_ARTIFACT: &str = "docs/evidence/2026-12-09_bench_snapshot_spread_rows.md";

/// The COMPARISON evidence: the same host, the same harness, the other
/// libraries. It is a SECOND artifact on purpose -- the numbers in it
/// were measured by a different process than the crate's own bench, so
/// they cannot live in the bench artifact without two truths in one
/// file. One constant, one oracle: the comparison table quotes THIS.
const COMPARISON_ARTIFACT: &str = "docs/evidence/2026-12-09_comparison_same_host.md";

/// The evidence artifacts are NOT published: the owner removed
/// `docs/evidence/` from the repository (2026-12-09), so a fresh checkout
/// has no file to read. The oracles that pin the published numbers to
/// those artifacts must SKIP -- loudly -- where the artifact is absent:
/// a gate that cannot see its evidence must not pretend to have checked
/// it. On the host that keeps the evidence in its working tree, every one
/// of them runs in full.
fn evidence_absent(path: &str) -> bool {
    if std::path::Path::new(path).exists() {
        return false;
    }
    eprintln!(
        "SKIP: {path} is not published (the evidence is local-only) -- this \
         oracle had nothing to check on this tree"
    );
    true
}

/// The evidence artifacts are LOCAL-ONLY: the owner removed
/// `docs/evidence/` and `docs/RISK_AUDIT.md` from the published tree
/// (2026-12-09), so a published doc that LINKS one of them links a file no
/// reader can fetch. The FIGURES stay published; the raw evidence does not.
///
/// This gate does NOT skip where the artifact is absent -- it is about the
/// PUBLIC DOCS, not about the artifact, so it must fire hardest exactly
/// where the artifact is missing: a fresh checkout. The artifact-backed
/// oracles skip loudly; this one is the policy they would otherwise guard
/// only by accident.
#[test]
fn test_the_published_docs_link_no_unpublished_artifact() {
    // 1. No published doc LINKS an unpublished file.
    for doc in ["README.md", "BENCHMARKS.md", "docs/USER_GUIDE.md"] {
        let text = read_doc(doc);
        for link in ["](docs/evidence/", "](docs/RISK_AUDIT.md"] {
            assert!(
                !text.contains(link),
                "TRIPWIRE FIRED: {doc} links `{link}` -- the evidence is local-only \
                 (not published), so every such link is a 404 for every reader"
            );
        }
    }

    // 2. The reader-facing measurement docs NAME no artifact file: they
    // publish the figures and the COMMANDS that reproduce them, never a
    // path into a folder the reader cannot see.
    for doc in ["BENCHMARKS.md", "docs/USER_GUIDE.md"] {
        let text = read_doc(doc);
        for name in [
            "2026-10-26_pool_",
            "2026-10-27_multi_lineage",
            "2026-10-30_multi_lineage",
            "2026-10-31_multi_lineage",
            "2026-10-30_pool_",
            "2026-12-09_bench_snapshot",
            "2026-12-09_comparison",
        ] {
            assert!(
                !text.contains(name),
                "TRIPWIRE FIRED: {doc} names the artifact file `{name}` -- the \
                 evidence is local-only, so the doc must name the RUN and the \
                 HARNESS, not a file no reader can fetch"
            );
        }
    }

    // 3. The guide carries no storm CLOCK column: a wall-clock figure copied
    // into prose is stale on the next run with nothing to re-derive it.
    let guide = read_doc("docs/USER_GUIDE.md");
    for token in ["wall_ms", "monitor_checks"] {
        assert!(
            !guide.contains(token),
            "docs/USER_GUIDE.md carries `{token}` -- a wall-clock storm column that \
             every fresh run invalidates; state the deterministic buckets and let \
             BENCHMARKS.md carry the figures"
        );
    }

    // 4. The published CRATE carries neither: the manifest excludes them, so
    // `cargo package` cannot ship a doc that names a file it does not have.
    let manifest = read_doc("Cargo.toml");
    for excluded in ["docs/evidence/", "docs/RISK_AUDIT.md"] {
        assert!(
            manifest.contains(excluded),
            "TRIPWIRE FIRED: Cargo.toml does not exclude `{excluded}` -- the \
             published .crate would carry an artifact the public tree does not \
             have, and the docs that name it would point at nothing"
        );
    }

    // 5. The GIT tree carries neither: the files stay on the owner's disk as
    // local working material, untracked and ignored.
    let listed = std::process::Command::new("git")
        .args(["ls-files", "--", "docs/evidence", "docs/RISK_AUDIT.md"])
        .output();
    match listed {
        Ok(out) if out.status.success() => {
            let tracked = String::from_utf8_lossy(&out.stdout);
            assert!(
                tracked.trim().is_empty(),
                "TRIPWIRE FIRED: the git tree still tracks {} -- the owner decided \
                 the evidence is local-only; untrack it (git rm -r --cached) and \
                 ignore it",
                tracked.trim().lines().count()
            );
        }
        Ok(out) => {
            eprintln!(
                "SKIP: `git ls-files` failed ({}): the tracked-evidence check did \
                 not run",
                out.status
            );
        }
        Err(e) => {
            eprintln!("SKIP: `git` is not available ({e}): the tracked-evidence check did not run");
        }
    }
}
/// The CRC32 frame rows cannot be FAST, and the floor is the ALGORITHM,
/// not a measurement: the frame seal is a BITWISE CRC-32 over 36 bytes
/// (task 8 + opcode 4 + payload data 24) at 8 iterations per byte, so a
/// real frame costs ~52 ns. The 2026-12-09 artifact published 7.6 ns and
/// 2.0 ns for two of those rows because rustc hoisted the loop-invariant
/// frame out of the timed window -- a broken reading is FASTER than the
/// truth, so no ceiling can catch it.
///
/// This test needs no artifact: it reads the DOC and asks whether the
/// published number could be true. Always on, for the same reason as the
/// publication-policy gate above.
#[test]
fn test_the_crc_frame_rows_cannot_be_below_the_algorithm_floor() {
    const FLOOR_NS: f64 = 20.0;
    let doc = read_doc("BENCHMARKS.md");
    for label in [
        "`process_token.to_bytes()`",
        "`ProcessToken::from_bytes()`",
        "`ProcessToken::write_to(&mut sink)`",
    ] {
        let row = doc
            .lines()
            .find(|l| l.starts_with(&format!("| {label} |")))
            .unwrap_or_else(|| panic!("BENCHMARKS.md has no row for {label}"));
        let cell = row
            .split('|')
            .map(str::trim)
            .find(|c| c.contains('~'))
            .unwrap_or_else(|| panic!("{label} row carries no cost cell: {row}"));
        let after = cell
            .split_once('~')
            .unwrap_or_else(|| panic!("{label} cost cell has no ~: {cell}"))
            .1;
        let mut parts = after.split_whitespace();
        let value: f64 = parts
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("{label} cost cell is not a number: {cell}"));
        let unit = parts.next().unwrap_or("ns");
        let ns = match unit {
            "us" => value * 1000.0,
            "ms" => value * 1_000_000.0,
            _ => value,
        };
        assert!(
            ns >= FLOOR_NS,
            "TRIPWIRE FIRED: {label} publishes ~{value} {unit} ({ns} ns), below the \
             {FLOOR_NS} ns floor of the bitwise CRC32 seal (36 bytes x 8 bit \
             iterations). A frame cannot be framed and sealed that fast: the work \
             was hoisted out of the timed window, or the row quotes a pre-seal \
             number that never existed on this wire."
        );
    }
}

/// The two bench-gate flavors must carry the SAME ceilings and the SAME
/// floors: one platform running a gate the other never checks is a lane
/// that ships ungated.
#[test]
fn test_the_bench_gate_flavors_agree_on_keys_and_floors() {
    fn keys(path: &str) -> Vec<String> {
        let src = read_doc(path);
        let mut out: Vec<String> = Vec::new();
        for line in src.lines() {
            let trimmed = line.trim().trim_end_matches(',').trim_matches('"');
            if trimmed.contains('/') && trimmed.contains(':') {
                let head = trimmed.split(':').next().unwrap_or("");
                let tail = trimmed.split(':').nth(1).unwrap_or("");
                if !head.contains(' ')
                    && !head.is_empty()
                    && tail.chars().all(|c| c.is_ascii_digit())
                    && !tail.is_empty()
                {
                    out.push(trimmed.to_string());
                }
            }
        }
        out.sort();
        out
    }
    let sh = keys("scripts/bench_gate.sh");
    let ps = keys("scripts/bench_gate.ps1");
    assert!(
        !sh.is_empty() && !ps.is_empty(),
        "TRIPWIRE FIRED: no gate keys found in the bench_gate flavors -- the parity \
         check would pass vacuously"
    );
    assert_eq!(
        sh, ps,
        "TRIPWIRE FIRED: the bench_gate flavors disagree on their keys or floors -- \
         one platform would gate what the other does not. .sh: {sh:?} .ps1: {ps:?}"
    );
    // The floors that catch a hoisted measurement must be in BOTH flavors.
    for floor in [
        "layer4_layer5_diagnostics/process_token_to_bytes:30",
        "layer4_layer5_diagnostics/process_token_parse:30",
        "layer4_token_sink/token_write_to:30",
    ] {
        assert!(
            sh.iter().any(|k| k == floor) && ps.iter().any(|k| k == floor),
            "TRIPWIRE FIRED: the floor '{floor}' is missing from a bench_gate flavor -- \
             the gate that catches a hoisted (too FAST) measurement must run on both \
             platforms"
        );
    }
}

/// The streaming checkpoint recipe must seal the WHOLE body.
///
/// `crc32_ieee` is ONE-SHOT: it resets the checksum on every call, so a
/// recipe that sealed a body chunk by chunk with it stored the LAST
/// chunk's CRC -- and the restore side, which compares the CRC of the
/// whole body, then rejected every checkpoint over one chunk as "torn".
/// The recipe must use the STREAMING twin (`crc32_ieee_update`), and the
/// restore side must compare with the one-shot over the whole body.
#[test]
fn the_streaming_checkpoint_recipe_seals_the_whole_body() {
    let guide = read_doc("docs/USER_GUIDE.md");

    let write_at = guide
        .find("fn write_checkpoint(")
        .expect("the streaming checkpoint recipe is gone from the guide");
    let write_window = &guide[write_at..(write_at + 2000).min(guide.len())];
    assert!(
        write_window.contains("crc32_ieee_update("),
        "TRIPWIRE FIRED: the streaming recipe does not use the STREAMING crc \
         (crc32_ieee_update) -- the one-shot crc32_ieee RESETS the checksum on \
         every chunk, so a checkpoint over 64 KiB stores the last chunk's CRC \
         and the restore side rejects it as torn"
    );
    assert!(
        !write_window.contains("= snubber::crc32_ieee("),
        "TRIPWIRE FIRED: the streaming recipe seals with the ONE-SHOT \
         crc32_ieee -- it resets the checksum on every chunk, so only the last \
         chunk's CRC is stored"
    );

    let restore_at = guide
        .find("fn restore(digest: &StateDigest")
        .expect("the checkpoint restore recipe is gone from the guide");
    let restore_window = &guide[restore_at..(restore_at + 1200).min(guide.len())];
    assert!(
        restore_window.contains("snubber::crc32_ieee(&body)"),
        "TRIPWIRE FIRED: the restore side does not compare the WHOLE body's CRC \
         with the crate's own crc32_ieee"
    );
}

/// Measured latencies have exactly one home in the public docs:
/// BENCHMARKS.md. Every `~<number>` citation there must round or truncate
/// from the committed bench evidence artifact — no doc carries an
/// independent copy of the numbers. A second rule keeps it that way:
/// README.md and docs/USER_GUIDE.md must quote no latency figure at all,
/// only a link. The two BENCHMARKS.md sections that cite the same artifact
/// row must also share a value, so one section cannot be refreshed alone.
#[test]
fn test_bench_numbers_match_evidence_artifact() {
    let artifact = BENCH_ARTIFACT;
    let comparison = COMPARISON_ARTIFACT;
    let bench_present = !evidence_absent(artifact);
    let comparison_present = !evidence_absent(comparison);
    if !bench_present && !comparison_present {
        return;
    }
    let rows = if bench_present {
        artifact_measurements(&read_doc(artifact))
    } else {
        Vec::new()
    };
    if bench_present {
        assert!(
            rows.len() >= 40,
            "artifact parser found only {} measurement rows in {artifact} — the \
             committed table shape changed and this oracle is going vacuously green",
            rows.len()
        );
    }

    let bench_doc = read_doc("BENCHMARKS.md");

    // The COMPARISON table quotes the comparison artifact; the bench
    // table quotes this one. A citation is REAL if a frozen artifact
    // carries it -- and each table's OWN rows are pinned to their own
    // artifact by the two pairing oracles below.
    let comparison_rows = if comparison_present {
        artifact_measurements(&read_doc(comparison))
    } else {
        Vec::new()
    };

    let mut checked = 0usize;
    let citations = tilde_citations(&bench_doc);
    for c in &citations {
        if c.skip.is_some() {
            continue;
        }
        assert!(
            rows.iter()
                .chain(comparison_rows.iter())
                .any(|(m, m_micros, _)| citation_matches(c, *m, *m_micros)),
            "TRIPWIRE FIRED: BENCHMARKS.md cites '{}' but no row of {} or {} \
             rounds or truncates to it. Re-run `cargo bench`, refresh the \
             artifact from target/bench/snapshot.md, and update every \
             BENCHMARKS.md citation to the artifact value — never the \
             artifact to the docs.",
            c.raw,
            artifact,
            comparison
        );
        checked += 1;
    }
    if bench_present || comparison_present {
        assert!(
            checked >= 40,
            "only {checked} bench citations were checked in BENCHMARKS.md — \
             the token scan broke (units or table shapes renamed?) and \
             a green result here means nothing"
        );
    }

    // The numbers must not migrate back: other public docs link to
    // BENCHMARKS.md and quote no latency figure themselves. The guide's
    // quick reference carries structural costs (footprints, lock and
    // atomic counts) — those parse as no citation, and any measured
    // `~<number> ns|µs` value in it fails here.
    for doc in ["README.md", "docs/USER_GUIDE.md"] {
        let stolen: Vec<String> = tilde_citations(&read_doc(doc))
            .into_iter()
            .filter(|c| c.skip.is_none())
            .map(|c| c.raw)
            .collect();
        assert!(
            stolen.is_empty(),
            "TRIPWIRE FIRED: {doc} quotes latency figures {stolen:?} — \
             measured numbers live in BENCHMARKS.md only; replace them \
             with a link to it"
        );
    }
}

/// The oracle above proves a number is REAL SOMEWHERE in the artifact; it does
/// not prove the number belongs to the row that quotes it. Measured 2026-10-30:
/// `pool.expired_lanes(lease) (4 lanes)` was published as `~5.4 ns` while the
/// committed artifact reads **516.2 ns** and the suite stayed green, because a
/// different row — `SnubberGuard::new + commit` — measures 5.4 ns. A 96x
/// misquote survives an existence check forever.
///
/// This test pairs each BENCHMARKS.md row with the artifact row it names and
/// requires every citation inside that row to round or truncate from THAT
/// measurement. Rows the artifact has no label for (prose-only rows,
/// structural costs) stay under the existence oracle; contended rows, which
/// the doc lists by their Criterion key, are resolved through the exporter's
/// key-to-label map so they are paired too.
#[test]
fn test_bench_rows_quote_their_own_measurement() {
    if evidence_absent(BENCH_ARTIFACT) {
        return;
    }
    let artifact_text = read_doc(BENCH_ARTIFACT);
    let bench_doc = read_doc("BENCHMARKS.md");

    let mut by_label: Vec<(String, f64, bool)> = Vec::new();
    for line in artifact_text.lines().filter(|line| line.starts_with("| `")) {
        let label = normalize_cell(line.split('|').nth(1).unwrap_or(""));
        if let Some((value, micros, _)) = artifact_measurements(line).into_iter().next() {
            by_label.push((label, value, micros));
        }
    }
    assert!(
        by_label.len() >= 40,
        "row parser found only {} labelled measurements in {BENCH_ARTIFACT} — \
         the artifact table changed shape and this oracle is going vacuously \
         green",
        by_label.len()
    );

    let sh_map = exporter_labels(&read_doc("scripts/bench.sh"), "labels = {", ":");

    let mut paired = 0usize;
    for line in bench_doc.lines().filter(|line| line.starts_with("| `")) {
        let cell = normalize_cell(line.split('|').nth(1).unwrap_or(""));
        let measurement = by_label
            .iter()
            .find(|(label, _, _)| cell.starts_with(label))
            .map(|(_, value, micros)| (*value, *micros))
            // Contended rows are keyed by their Criterion key: the exporter
            // map says which published label that key carries.
            .or_else(|| {
                let label = sh_map
                    .iter()
                    .find(|(key, _)| cell == normalize_cell(key))
                    .map(|(_, label)| normalize_cell(label))?;
                by_label
                    .iter()
                    .find(|(row_label, _, _)| *row_label == label)
                    .map(|(_, value, micros)| (*value, *micros))
            });
        let Some((value, micros)) = measurement else {
            continue;
        };
        for citation in tilde_citations(line) {
            if citation.skip.is_some() {
                continue;
            }
            assert!(
                citation_matches(&citation, value, micros),
                "TRIPWIRE FIRED: the BENCHMARKS.md row {cell:?} quotes {} but \
                 its own artifact measurement is {value} — the number came from \
                 a different row. Refresh the row to its own measurement, never \
                 borrow a value that happens to exist elsewhere in the artifact.",
                citation.raw
            );
            paired += 1;
        }
    }
    assert!(
        paired >= 30,
        "only {paired} citations were paired to their own row — the row parser \
         or the table shape broke and a green result here means nothing"
    );
}

/// The mean is the number that HIDES a slow core: one batch that ran on
/// a loaded core moves the mean and nothing else. The spread table
/// (median, p90, p99, worst batch) is the distribution of the SAME run,
/// so it needs its own oracle — the existence check would happily
/// accept a p99 borrowed from another row's median.
///
/// The rule: every spread row quotes its OWN artifact row, one number
/// per column, in the artifact's column order.
#[test]
fn test_the_spread_rows_quote_their_own_measurement() {
    if evidence_absent(BENCH_ARTIFACT) {
        return;
    }
    let artifact_text = read_doc(BENCH_ARTIFACT);
    let bench_doc = read_doc("BENCHMARKS.md");

    const HEADER: &str = "| Operation | Median | p90 | p99 | Worst batch | Notes |";
    let Some(start) = artifact_text.find(HEADER) else {
        panic!(
            "TRIPWIRE FIRED: the bench artifact carries no spread table -- the \
             exporter must publish the distribution beside the mean"
        );
    };
    // The tail starts AFTER the header LINE: the header text is only a
    // prefix of its line, so slicing at the text length would start the
    // scan on the header's own remainder and break on the first row.
    let after_header = start + HEADER.len();
    let tail = match artifact_text[after_header..].find('\n') {
        Some(offset) => &artifact_text[after_header + offset + 1..],
        None => "",
    };

    let mut by_label: Vec<(String, Vec<(f64, bool)>)> = Vec::new();
    for line in tail.lines() {
        if line.starts_with("|---") {
            continue;
        }
        if !line.starts_with("| `") {
            break;
        }
        let label = normalize_cell(line.split('|').nth(1).unwrap_or(""));
        let values: Vec<(f64, bool)> = artifact_measurements(line)
            .into_iter()
            .map(|(value, micros, _)| (value, micros))
            .collect();
        by_label.push((label, values));
    }
    assert!(
        by_label.len() >= 40,
        "the spread table carried only {} rows -- the table shape broke and a \
         green result here means nothing",
        by_label.len()
    );

    const HEADING: &str = "## Spread of each run";
    let Some(doc_start) = bench_doc.find(HEADING) else {
        panic!(
            "TRIPWIRE FIRED: BENCHMARKS.md has no {HEADING} section -- the \
             distribution the artifact carries is not published"
        );
    };
    let doc_tail = &bench_doc[doc_start..];

    let mut checked = 0usize;
    for line in doc_tail.lines() {
        if !line.starts_with("| Layer") {
            continue;
        }
        let cells: Vec<&str> = line.split('|').collect();
        let operation = normalize_cell(cells.get(2).copied().unwrap_or(""));
        let Some((_, values)) = by_label.iter().find(|(label, _)| *label == operation) else {
            continue;
        };
        let citations: Vec<Citation> = tilde_citations(line)
            .into_iter()
            .filter(|citation| citation.skip.is_none())
            .collect();
        assert_eq!(
            citations.len(),
            values.len(),
            "TRIPWIRE FIRED: the spread row for {operation} quotes {} numbers, \
             its artifact row carries {} -- one number per column, in order",
            citations.len(),
            values.len()
        );
        for (citation, (value, micros)) in citations.iter().zip(values.iter()) {
            assert!(
                citation_matches(citation, *value, *micros),
                "TRIPWIRE FIRED: the spread row {operation} quotes {} but its own \
                 artifact measurement is {value} -- the number came from a \
                 different column or a different row",
                citation.raw
            );
            checked += 1;
        }
    }
    assert!(
        checked >= 40,
        "only {checked} spread citations were paired to their own row -- the \
         table shape broke and a green result here means nothing"
    );
}

/// The COMPARISON table (the same host, the same harness, the other
/// libraries) carries the same discipline as the bench table: every
/// number it quotes comes from the COMPARISON artifact. A comparison
/// table is exactly where a borrowed number hides -- the neighbours are
/// all in the same ballpark, so nobody would notice a row that quotes
/// its neighbour's figure.
#[test]
fn test_the_comparison_rows_quote_their_own_measurement() {
    if evidence_absent(COMPARISON_ARTIFACT) {
        return;
    }
    let artifact_text = read_doc(COMPARISON_ARTIFACT);
    let bench_doc = read_doc("BENCHMARKS.md");

    let mut by_label: Vec<(String, f64, bool)> = Vec::new();
    for line in artifact_text.lines().filter(|line| line.starts_with("| `")) {
        let label = normalize_cell(line.split('|').nth(1).unwrap_or(""));
        if let Some((value, micros, _)) = artifact_measurements(line).into_iter().next() {
            by_label.push((label, value, micros));
        }
    }
    assert!(
        by_label.len() >= 8,
        "the comparison artifact carried only {} rows -- the table shape broke \
         and a green result here means nothing",
        by_label.len()
    );

    let mut checked = 0usize;
    for line in bench_doc.lines().filter(|line| line.starts_with("| `")) {
        let cell = normalize_cell(line.split('|').nth(1).unwrap_or(""));
        // Only the COMPARISON rows: a bench row is not named by a
        // comparison label (the comparison names snubber's rows
        // differently on purpose), so it is skipped here and owned by
        // the bench oracle.
        let Some((_, value, micros)) = by_label.iter().find(|(label, _, _)| *label == cell) else {
            continue;
        };
        for citation in tilde_citations(line) {
            if citation.skip.is_some() {
                continue;
            }
            assert!(
                citation_matches(&citation, *value, *micros),
                "TRIPWIRE FIRED: the comparison row {cell:?} quotes {} but its own \
                 artifact measurement is {value} -- the number came from a \
                 different row",
                citation.raw
            );
            checked += 1;
        }
    }
    assert!(
        checked >= 8,
        "only {checked} comparison citations were paired to their own row -- \
         the table shape broke and a green result here means nothing"
    );
}
/// above matches VALUES only, so a renamed API leaves a stale label that no
/// test notices: measured 2026-10-28 the erased row still said
/// `enter_erased_auto` while `benches/admission_bench.rs` calls
/// `arm_probe_auto` — same ~205 ns, opposite lifetime (the probe releases
/// its admission slot at entry; the holding path keeps it until settle).
#[test]
fn test_bench_erased_row_names_the_api_the_bench_calls() {
    let bench_doc = read_doc("BENCHMARKS.md");
    let bench_src = read_doc("benches/admission_bench.rs");
    assert!(
        bench_src.contains("arm_probe_auto"),
        "the erased bench no longer calls arm_probe_auto — update this pin \
         together with the bench, never the doc alone"
    );
    assert!(
        bench_doc.contains("| `arm_probe_auto` + `commit` |"),
        "TRIPWIRE FIRED: the erased row must be labelled with the API the \
         bench calls (`arm_probe_auto`), not a sync/holding namesake"
    );
    for stale in ["`enter_erased_auto`", "`enter_holding_auto`"] {
        assert!(
            !bench_doc.contains(stale),
            "TRIPWIRE FIRED: {stale} is not what any bench measures — \
             `enter_erased_auto` holds the slot for the whole transaction and \
             `enter_holding_auto` does not exist; a reader would benchmark the \
             wrong lifetime"
        );
    }
}

/// The erased row was ONE instance of a class: the label of every other row
/// was pinned by nothing either, and the two exporters that render
/// `target/bench/snapshot.md` carried their own, third copy of every label.
/// This gate closes the class:
///
/// 1. `scripts/bench.sh` and `scripts/bench.ps1` publish the SAME 50+ labels
///    (a fix applied to one exporter only is a drift).
/// 2. Every literal `bench_function("key")` in the bench source is mapped, so
///    no row is published under a bare snake_case key.
/// 3. For each mapped bench, its closure CALLS at least one function whose
///    name appears in its label. This is what fails when an API is renamed
///    but its row is not: the label names something the bench never runs.
/// 4. The committed artifact and BENCHMARKS.md carry that same spelling, so
///    the doc, the exporter and the frozen numbers cannot label one
///    measurement three ways. Contended rows are listed in BENCHMARKS.md by
///    their Criterion key, so only the artifact arm applies to them.
///
/// Not covered: a label may name a real API the closure calls and still
/// describe it badly (`node.enter + commit` for a scoped cycle passes). The
/// gate catches wrong NAMES, not imprecise prose.
#[test]
fn test_bench_labels_name_what_the_bench_calls() {
    let bench_src = read_doc("benches/admission_bench.rs");
    let sh_map = exporter_labels(&read_doc("scripts/bench.sh"), "labels = {", ":");
    let ps_map = exporter_labels(&read_doc("scripts/bench.ps1"), "$labels = @{", "=");
    assert!(
        sh_map.len() >= 50,
        "the exporter label maps shrank to {} entries — the parser or the map broke",
        sh_map.len()
    );
    assert_eq!(
        sh_map, ps_map,
        "TRIPWIRE FIRED: scripts/bench.sh and scripts/bench.ps1 publish different \
         labels for the same Criterion keys; one snapshot table, one spelling"
    );

    let bench_bodies = bench_bodies(&bench_src);
    assert!(
        bench_bodies.len() >= 40,
        "closure parser found only {} literal bench functions — the bench file \
         changed shape and this oracle is going vacuously green",
        bench_bodies.len()
    );

    for (key, _) in &bench_bodies {
        assert!(
            sh_map.iter().any(|(k, _)| k == key),
            "TRIPWIRE FIRED: bench `{key}` is not mapped in either exporter — it \
             would publish under its snake_case function name next to mapped rows"
        );
    }
    let loop_prefixes = format_bench_prefixes(&bench_src);
    assert!(
        !loop_prefixes.is_empty(),
        "no loop-built bench found — the contended group changed shape"
    );

    for (key, body) in &bench_bodies {
        let label = &sh_map
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, l)| l)
            .expect("every literal key is mapped (asserted above)");
        let calls = called_names(body);
        let label_lc = label.to_lowercase();
        assert!(
            calls
                .iter()
                .any(|c| c.len() > 2 && label_lc.contains(&c.to_lowercase())),
            "TRIPWIRE FIRED: bench `{key}` is labelled {label:?}, but its closure \
             calls only {calls:?} — the row names an API the bench never runs \
             (measured 2026-10-28: the erased row said `enter_erased_auto` while \
             the bench called `arm_probe_auto`)"
        );
    }

    let artifact_cells = if evidence_absent(BENCH_ARTIFACT) {
        Vec::new()
    } else {
        operation_cells(&read_doc(BENCH_ARTIFACT))
    };
    let doc_cells = operation_cells(&read_doc("BENCHMARKS.md"));
    for (key, label) in &sh_map {
        let wanted = normalize_cell(label);
        if !artifact_cells.is_empty() {
            assert!(
                artifact_cells.iter().any(|c| c.starts_with(&wanted)),
                "TRIPWIRE FIRED: the committed bench artifact has no row labelled \
                 {label:?} (key `{key}`) — the exporter label moved but the snapshot \
                 was not refreshed, or the artifact was hand-edited away from it"
            );
        }
        if loop_prefixes.iter().any(|p| key.starts_with(p)) {
            continue;
        }
        // The contended table lists a row by its Criterion key instead of the
        // exporter label; that is still one row for one bench, spelled once.
        assert!(
            doc_cells
                .iter()
                .any(|c| c.starts_with(&wanted) || c.starts_with(key.as_str())),
            "TRIPWIRE FIRED: BENCHMARKS.md has no row labelled {label:?} (key \
             `{key}`) — either add the row or rename it to the exporter's \
             spelling; a reader cannot match the doc to the artifact otherwise"
        );
    }
}

/// `<key> -> <label>` pairs from an exporter's label map, parsed without a
/// regex crate: the block runs from `opener` to the first line that is `}`.
///
/// Offsets are summed from `split_inclusive('\n')` lengths, not from
/// `lines()` plus a hard-coded `+ 1`: `lines()` strips `\r`, so that sum
/// walks backwards one byte per line on a CRLF checkout, cuts the block
/// short and drops the map's tail — the two exporters then disagree.
fn exporter_labels(src: &str, opener: &str, sep: &str) -> Vec<(String, String)> {
    let start = src
        .find(opener)
        .unwrap_or_else(|| panic!("export label map `{opener}` missing"));
    let block = &src[start + opener.len()..];
    let mut end = None;
    let mut offset = 0usize;
    for line in block.split_inclusive('\n') {
        if line.trim() == "}" {
            end = Some(offset);
            break;
        }
        offset += line.len();
    }
    let end = end.unwrap_or_else(|| panic!("export label map `{opener}` never closes"));
    let mut out = Vec::new();
    for line in block[..end].lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix('"') else {
            continue;
        };
        let Some((key, rest)) = rest.split_once('"') else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix(sep) else {
            continue;
        };
        let Some(rest) = rest.trim().strip_prefix('"') else {
            continue;
        };
        let Some((label, _)) = rest.split_once('"') else {
            continue;
        };
        out.push((key.to_string(), label.to_string()));
    }
    out
}

/// The label parser must give the same map on a CRLF checkout as on LF;
/// GitHub's Windows runner checks the tree out with CRLF while an LF host
/// stays green. The fixture carries enough rows that a one-byte drift per
/// line drops the last row whole: a two-row map only loses punctuation, and
/// the parser tolerates a missing trailing comma, so it cannot see the
/// defect at all.
#[test]
fn exporter_labels_read_a_crlf_checkout() {
    const ROWS: [(&str, &str); 6] = [
        ("a", "alpha"),
        ("b", "beta"),
        ("c", "charlie"),
        ("d", "delta"),
        ("e", "echo"),
        ("f", "foxtrot"),
    ];
    fn map(eol: &str) -> String {
        let mut src = String::from("labels = {");
        src.push_str(eol);
        for (key, label) in ROWS {
            src.push_str(&format!("    \"{key}\" = \"{label}\","));
            src.push_str(eol);
        }
        src.push('}');
        src.push_str(eol);
        src
    }
    let want: Vec<(String, String)> = ROWS
        .iter()
        .map(|(key, label)| (key.to_string(), label.to_string()))
        .collect();
    assert_eq!(exporter_labels(&map("\n"), "labels = {", "="), want);
    assert_eq!(
        exporter_labels(&map("\r\n"), "labels = {", "="),
        want,
        "TRIPWIRE FIRED: a CRLF checkout truncates the exporter label map"
    );
}

/// `(key, closure body)` for every `bench_function("key", |b| { … })`, found
/// by brace matching that skips string literals (bodies contain `{:?}`).
fn bench_bodies(src: &str) -> Vec<(String, String)> {
    const CALL: &str = "bench_function(\"";
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(hit) = src[pos..].find(CALL) {
        let key_start = pos + hit + CALL.len();
        let Some(key_len) = src[key_start..].find('"') else {
            break;
        };
        let key = &src[key_start..key_start + key_len];
        let Some(pipe) = src[key_start..].find("|b|") else {
            break;
        };
        let pipe = key_start + pipe;
        let Some(brace) = src[pipe..].find('{') else {
            break;
        };
        let brace = pipe + brace;
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        let mut end = None;
        for (off, ch) in src[brace..].char_indices() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
                continue;
            }
            match ch {
                '"' => in_string = true,
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(brace + off);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else { break };
        out.push((key.to_string(), src[brace..=end].to_string()));
        pos = end;
    }
    out
}

/// Literal prefixes of the loop-built bench names (`format!("key_{n}")`).
fn format_bench_prefixes(src: &str) -> Vec<String> {
    const FMT: &str = "format!(\"";
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(hit) = src[pos..].find(FMT) {
        let start = pos + hit + FMT.len();
        let Some(open) = src[start..].find('{').map(|i| start + i) else {
            break;
        };
        let prefix = &src[start..open];
        if !prefix.is_empty() {
            out.push(prefix.to_string());
        }
        pos = open;
    }
    out
}

/// Identifiers immediately followed by `(`, wherever they are called.
fn called_names(body: &str) -> Vec<String> {
    let chars: Vec<char> = body.chars().collect();
    let mut out: Vec<String> = Vec::new();
    for (i, ch) in chars.iter().enumerate() {
        if *ch != '(' || i == 0 {
            continue;
        }
        let mut j = i;
        while j > 0 && (chars[j - 1].is_ascii_alphanumeric() || chars[j - 1] == '_') {
            j -= 1;
        }
        if j == i {
            continue;
        }
        let name: String = chars[j..i].iter().collect();
        if name
            .chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_')
            .unwrap_or(false)
            && !out.contains(&name)
        {
            out.push(name);
        }
    }
    out
}

/// First cell of every markdown table row, backticks stripped, arrow folded
/// to ASCII, whitespace collapsed — comparable across the three files.
fn operation_cells(doc: &str) -> Vec<String> {
    doc.lines()
        .filter(|line| line.starts_with("| "))
        .filter_map(|line| line.split('|').nth(1))
        .map(normalize_cell)
        .filter(|cell| {
            !cell.is_empty() && cell != "Operation" && cell.chars().any(|c| c.is_alphanumeric())
        })
        .collect()
}

fn normalize_cell(cell: &str) -> String {
    let mut out = String::with_capacity(cell.len());
    let mut pending_space = false;
    for ch in cell.chars() {
        if ch == '`' {
            continue;
        }
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        match ch {
            '→' => out.push_str("->"),
            other => out.push(other),
        }
    }
    out
}

/// Body and declared names of a `## <version>` CHANGELOG section: the body has
/// every `<!-- api-breaks ... -->` block stripped, and the names come from the
/// first such block (one token per line, `#` comments and blanks skipped).
/// Stripping matters: a name that only appears inside the block would otherwise
/// satisfy a `contains` check against the section it lives in.
fn changelog_section(changelog: &str, version: &str) -> Option<(String, Vec<String>)> {
    let heading = format!("## {version}");
    let start = changelog.find(&heading)?;
    let after_heading = changelog[start + heading.len()..].chars().next();
    if !matches!(after_heading, None | Some(' ' | '—' | '-')) {
        return None;
    }
    let after = start + heading.len();
    let end = changelog[after..]
        .find("\n## ")
        .map(|n| after + n)
        .unwrap_or(changelog.len());
    let section = &changelog[start..end];

    // Line-oriented: a block opens only on a line that STARTS with `<!--` and
    // names api-breaks, and closes on a line that starts with `-->`. Prose may
    // mention the marker inline (it does), and a substring scan would swallow
    // the rest of the section looking for a terminator.
    let mut body = String::with_capacity(section.len());
    let mut names = Vec::new();
    let mut in_block = false;
    for line in section.split_inclusive('\n') {
        let trimmed = line.trim();
        if in_block {
            if trimmed.starts_with("-->") {
                in_block = false;
            } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
                names.push(trimmed.to_string());
            }
            continue;
        }
        if trimmed.starts_with("<!--") && trimmed.contains("api-breaks") {
            assert!(
                !trimmed.ends_with("-->"),
                "TRIPWIRE FIRED: the api-breaks declaration must be one name per \
                 line inside a multi-line comment — {version} opens and closes it \
                 on the same line, which the release gate cannot read"
            );
            in_block = true;
            continue;
        }
        body.push_str(line);
    }
    assert!(
        !in_block,
        "TRIPWIRE FIRED: the `<!-- api-breaks` block in CHANGELOG.md {version} \
         never closes with `-->`"
    );
    Some((body, names))
}

/// `scripts/check_api_diff.{sh,ps1}` let a deliberate break through only when
/// the removed name is declared. The PUBLISHED channel is the
/// `<!-- api-breaks ... -->` block in the CHANGELOG section for that version
/// (CI checks out the repository and sees it); `api-breaks/<version>.txt` is
/// the local audit copy, gitignored. Three laws:
///
/// 1. A local manifest without a published block is a declaration CI cannot
///    see — the release host would pass a break the runner then fails.
/// 2. When both exist they must name the same set, or the local copy has
///    drifted from what a reader (and the gate on CI) can verify.
/// 3. Every declared name must appear in the CHANGELOG PROSE for the version,
///    or a consumer upgrading reads silence where the break is.
#[test]
fn test_declared_api_breaks_are_in_the_changelog() {
    let cargo = read_doc("Cargo.toml");
    let version = cargo
        .lines()
        .filter_map(|line| line.strip_prefix("version = \""))
        .next()
        .and_then(|rest| rest.split('"').next())
        .expect("Cargo.toml has no package version");

    let changelog = read_doc("CHANGELOG.md");
    let (body, block_names) = changelog_section(&changelog, version).unwrap_or_else(|| {
        panic!(
            "TRIPWIRE FIRED: CHANGELOG.md has no `## {version}` section — the \
             declaration channel and the release gate both look for it"
        )
    });

    let manifest_path = format!("api-breaks/{version}.txt");
    // Absent on CI (the folder is gitignored) — that is the normal case and
    // the published block alone must carry the declaration there.
    let manifest = std::fs::read_to_string(&manifest_path).ok();
    let manifest_names: Vec<String> = manifest
        .as_deref()
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    if manifest.is_none() && block_names.is_empty() {
        // No declaration for this version: nothing to reconcile. A release
        // that breaks an API fails Gate 6 instead of passing silently.
        return;
    }
    assert!(
        manifest.is_none() || !manifest_names.is_empty(),
        "TRIPWIRE FIRED: {manifest_path} exists but declares nothing — an empty \
         manifest turns the semver gate into a no-op; delete the file instead"
    );
    assert!(
        !block_names.is_empty(),
        "TRIPWIRE FIRED: {manifest_path} declares breaks but the CHANGELOG \
         `## {version}` section has no `<!-- api-breaks ... -->` block — CI \
         checks out the repository, sees no declaration, and Gate 6 fails red \
         on a change the release host passed. Publish the list with the break."
    );

    if manifest.is_some() {
        let mut sorted_block = block_names.clone();
        sorted_block.sort();
        sorted_block.dedup();
        let mut sorted_manifest = manifest_names.clone();
        sorted_manifest.sort();
        sorted_manifest.dedup();
        assert_eq!(
            sorted_block, sorted_manifest,
            "TRIPWIRE FIRED: the CHANGELOG `<!-- api-breaks -->` block and \
             {manifest_path} name different sets — the published declaration \
             and the audit copy disagree"
        );
    }

    // cargo-semver-checks names a removed item as `Type::method` but a new
    // field as `Type.field`; the CHANGELOG writes paths with `::`. Compare
    // with the separator normalised so the entry still has to be named.
    let body_dotted = body.replace("::", ".");
    for name in &block_names {
        assert!(
            body.contains(name) || body_dotted.contains(&name.replace("::", ".")),
            "TRIPWIRE FIRED: the {version} api-breaks block declares `{name}`, \
             but the section prose never names it — a consumer upgrading reads \
             silence where the break is"
        );
    }
}

/// The API gate must declare the diff it MEASURES.
///
/// Gate 6 diffs the working tree against the last release TAG, so the
/// declaration it compares against is the CHANGELOG section NEWER than that
/// tag -- the section under development. The gate used to read the section
/// NAMED BY THE MANIFEST, and since the manifest still carries the RELEASED
/// version, it compared the 0.9.0 -> 0.10.0 declaration against the 0.10.0
/// -> working tree diff: every PENDING break read as undeclared and every
/// PUBLISHED break as stale, and the gate was RED on a tree that broke
/// nothing since the last release.
///
/// Both flavors must carry the rule: they are twins, and a rule in one and
/// not the other is drift nobody sees until the OTHER OS runs it.
#[test]
fn test_the_api_gate_declares_against_the_section_under_development() {
    for path in ["scripts/check_api_diff.ps1", "scripts/check_api_diff.sh"] {
        let src = read_doc(path);
        assert!(
            src.contains("section under development"),
            "TRIPWIRE FIRED: {path} does not name the section under development as \
             the declaration channel -- the gate must declare the diff it \
             MEASURES (baseline tag -> working tree), not the section the \
             manifest names"
        );
        assert!(
            src.contains("newer than"),
            "TRIPWIRE FIRED: {path} does not scope the declaration to the \
             sections NEWER than the baseline tag -- the released section \
             describes an OLDER diff, and every one of its names reads as \
             stale"
        );
        assert!(
            src.contains("IN THE SOURCE"),
            "TRIPWIRE FIRED: {path} does not exempt a declared name that is \
             still in the source -- cargo-semver-checks has NO lint for a \
             changed return type, and a RENAME is declared on BOTH sides, so \
             flagging those made the gate red on a CORRECT declaration"
        );
    }
}

/// The 0.8 rename is a ONE-WAY door: the removed names must not crawl
/// back into the living docs. A guide that teaches `probe_erased_auto`
/// again teaches the exact trap the release removed -- a probe guard that
/// LOOKS like a lease, so `max_in_flight(1)` silently stops bounding live
/// erased workers. The CHANGELOG is exempt: it is the HISTORY, and it
/// must keep naming what the old API was called.
#[test]
fn test_removed_erased_names_do_not_come_back_to_the_living_docs() {
    for doc in ["docs/USER_GUIDE.md", "docs/INVARIANTS.md", "README.md"] {
        let text = read_doc(doc);
        for name in [
            "probe_erased",
            "enter_erased_holding",
            "enter_supervised_erased",
        ] {
            assert!(
                !text.contains(name),
                "TRIPWIRE FIRED: {doc} names `{name}` again -- that API is GONE \
                 since 0.8. The probe path is `arm_probe` / `arm_probe_auto` / \
                 `arm_supervised_probe`; the holding path is `enter_erased` / \
                 `enter_erased_auto`. A doc that names the old one teaches the \
                 old law."
            );
        }
    }
    // The living docs must name the NEW API, or the rename simply hid it.
    let guide = read_doc("docs/USER_GUIDE.md");
    for name in [
        "arm_probe_auto",
        "enter_erased_auto",
        "arm_supervised_probe",
    ] {
        assert!(
            guide.contains(name),
            "TRIPWIRE FIRED: docs/USER_GUIDE.md no longer names `{name}` -- the \
             renamed API must be the one a reader finds"
        );
    }
}

/// Any `manual_with_clock` snippet in the public docs must declare the
/// `ClockFn` shape (`fn() -> u64`) in the same fence. `ClockFn` is a fn
/// pointer, not a `u64`; a snippet that shows only the call makes a reader
/// guess the signature through a compiler error.
#[test]
fn test_clock_injection_snippets_declare_the_fn() {
    for doc in ["README.md", "docs/USER_GUIDE.md"] {
        let text = read_doc(doc);
        let mut rest = text.as_str();
        while let Some(pos) = rest.find("```rust") {
            let body = &rest[pos + "```rust".len()..];
            let end = body
                .find("```")
                .unwrap_or_else(|| panic!("{doc}: unterminated rust fence"));
            let fence = &body[..end];
            if fence.contains("manual_with_clock(") {
                assert!(
                    fence.contains(") -> u64 {"),
                    "TRIPWIRE FIRED: {doc} calls manual_with_clock without declaring \
                     `fn ...() -> u64` in the same snippet — ClockFn is a fn pointer, \
                     not a u64 value"
                );
            }
            rest = &body[end + 3..];
        }
    }
}

/// Public docs must not cite SnubberStats methods that the source does not
/// define. The quick reference once sold `success_permille` (the real
/// method is `success_rate_per_mille`), so a reader's autocomplete found
/// nothing; the exporter labels now use the real name, and this tripwire
/// keeps a phantom from creeping back in.
#[test]
fn test_snubberstats_method_names_match_source() {
    let node_src = node_source();
    assert!(
        node_src.contains("pub fn success_rate_per_mille"),
        "TRIPWIRE FIRED: src/node.rs lost `success_rate_per_mille` — update \
         the docs and the bench exporter labels together"
    );
    assert!(
        node_src.contains("pub fn shed_total"),
        "TRIPWIRE FIRED: src/node.rs lost `shed_total` — update the docs"
    );
    for doc in ["README.md", "docs/USER_GUIDE.md"] {
        assert!(
            !read_doc(doc).contains("success_permille"),
            "TRIPWIRE FIRED: {doc} cites `success_permille`, a method that does \
             not exist (the real one is `success_rate_per_mille`)"
        );
    }
}

/// Collects `src/...` tokens from prose so a renamed module cannot survive
/// as a stale pointer in the docs.
fn documented_source_paths(text: &str) -> Vec<&str> {
    let mut paths = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("src/") {
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '.' | '-')))
            .unwrap_or(tail.len());
        let path = tail[..end].trim_end_matches(&['.', '-'][..]);
        if path.len() > "src/".len() {
            paths.push(path);
        }
        rest = &tail[end..];
    }
    paths
}

/// Every module path the public docs cite must exist on disk.
#[test]
fn test_documented_module_paths_exist() {
    for doc in ["src/lib.rs", "README.md", "docs/USER_GUIDE.md"] {
        let text = read_doc(doc);
        for path in documented_source_paths(&text) {
            assert!(
                std::path::Path::new(path).exists(),
                "TRIPWIRE FIRED: {doc} cites '{path}', which does not exist — update the prose"
            );
        }
    }
}

/// The header above names one twin per `rust,no_run` fence. If a fence is
/// added, removed, or moved, this test goes red and the header must follow.
#[test]
fn test_no_run_fences_match_header() {
    fn collect_rs(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read src dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                collect_rs(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    let mut files = Vec::new();
    collect_rs(std::path::Path::new("src"), &mut files);

    let mut fences = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).expect("read source file");
        for (line_no, line) in text.lines().enumerate() {
            if line.contains("```rust,no_run") {
                fences.push(format!("{}:{}", file.display(), line_no + 1));
            }
        }
    }

    // 10 = the six pre-0.9 fences + `SnubberNode::scoped_async`
    // (the in-place async compensation, added in 0.9) + the lease
    // delivery (the reaper holds the slot across the compensation) +
    // `TrackedGuard::compensate` (the manual in-place compensation) +
    // the resource handover (the reaper holds the teardown token).
    const EXPECTED: usize = 10;
    assert_eq!(
        fences.len(),
        EXPECTED,
        "TRIPWIRE FIRED: found {} `rust,no_run` fences, header claims {EXPECTED}: {fences:?}",
        fences.len(),
    );

    for twin in [
        "tests/supervisor.rs",
        "tests/circuit_breaker.rs",
        "tests/stdin_digest.rs",
        "tests/erased.rs",
        "tests/worker_lifecycle.rs",
        "tests/diagnostics.rs",
        "tests/conduit.rs",
        "tests/scoped_transactions.rs",
    ] {
        assert!(
            std::path::Path::new(twin).exists(),
            "doc twin '{twin}' is gone — update the header twin map",
        );
    }
}

/// The User Guide describes the current state of the crate; release
/// history lives only in CHANGELOG.md (the audit-batch fix tables are
/// the "Audit-batch fix tables" appendix there). A guide that narrates
/// past releases reads stale the day after release, and its anchors rot
/// when the next audit renumbers the batches. Any of the history
/// constructs below reappearing in the guide fails the suite.
#[test]
fn test_guide_has_no_release_history() {
    let guide = read_doc("docs/USER_GUIDE.md");

    let forbidden: &[(&str, &str)] = &[
        (
            "## Fixed in 0.",
            "release-history heading — the audit tables live in the CHANGELOG appendix",
        ),
        (
            "## Fixed after 0.",
            "release-history heading — the audit tables live in the CHANGELOG appendix",
        ),
        (
            "## Extensibility (0.",
            "version-labelled heading — the chapter map holds without the version tag",
        ),
        (
            "> Hang layer (v0.",
            "header teaser narrating an old release — Layer 1.5 documents the current hang layer",
        ),
        (
            "> Extensibility (v0.",
            "header teaser narrating an old release — the Extensibility chapter documents the current surface",
        ),
        (
            "CHANGELOG",
            "a mention of the changelog file — the guide describes the current state and names no change records",
        ),
        (
            "0.6-shaped",
            "a version-shaped adjective — the manual states the current shape, not the one it replaced",
        ),
        (
            "0.6.x",
            "a version range in prose — no reader needs to know which release kept which behaviour",
        ),
        (
            "0.6 shape",
            "a version label on an API row — the row describes what the API IS",
        ),
        (
            "before 0.7.0",
            "a before/after comparison — the guide describes the current trait bounds",
        ),
        (
            "since v3",
            "a wire-version archaeology — the frame version is stated once, as the current one",
        ),
        (
            "restated (0.",
            "a version-labelled restatement — a law is restated without a release tag",
        ),
        (
            "the 0.7 verdict",
            "a story about a removed verdict — the guide states the current verdict",
        ),
        (
            "single-verdict trap",
            "a story about a past defect — the current structure speaks for itself",
        ),
        (
            "the old shape",
            "a before/after comparison — the guide describes the current contract",
        ),
        (
            "used to live only",
            "a before/after comparison — the guide describes where the loss is counted NOW",
        ),
        (
            "the frame is now v8",
            "a wire-version archaeology — the frame version is one current number",
        ),
        (
            "frame stays v8",
            "a wire-version archaeology — the frame version is one current number",
        ),
    ];

    for (token, why) in forbidden {
        assert!(
            !guide.contains(token),
            "TRIPWIRE FIRED: docs/USER_GUIDE.md carries release history ({token}…): {why}. \
             The guide describes the current state; move history to CHANGELOG.md"
        );
    }

    // A MINOR VERSION in the prose ("the 0.7 verdict", "keeps 0.6.x", a full
    // "0.10.0") is release history in disguise: a reader cannot act on it and
    // it rots the day after the next release. The guide carries NONE -- not
    // even a latency: a manual quotes no measured figure (that is
    // BENCHMARKS.md's job), and an unsourced "0.1 ms" is a number nobody
    // measured.
    let mut minors: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    while let Some(pos) = guide[cursor..].find("0.") {
        let at = cursor + pos;
        let tail = &guide[at + 2..];
        let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            minors.push(format!("0.{digits}"));
        }
        cursor = at + 2;
    }
    assert!(
        minors.is_empty(),
        "TRIPWIRE FIRED: docs/USER_GUIDE.md carries the minor version(s) {minors:?} in its \
         prose -- a manual states the current contract; the release history lives in \
         CHANGELOG.md (and the guide quotes no latency figure at all)"
    );

    // The ONLY version-shaped strings the guide may carry are NAMED and
    // justified: the Linux feature ("cgroup v2") and the crate's own CURRENT
    // wire version. Every other "v<digit>" is archaeology.
    let mut versions: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    while let Some(pos) = guide[cursor..].find('v') {
        let at = cursor + pos;
        let tail = &guide[at + 1..];
        let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            // A TOKEN, not a fragment: an API name that merely CONTAINS a
            // digit is a name, not a version claim, so the boundaries must
            // hold on both sides.
            let before: String = guide[..at]
                .chars()
                .rev()
                .take(12)
                .collect::<Vec<char>>()
                .into_iter()
                .rev()
                .collect();
            let boundary_before = !before
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            let after = &tail[digits.len()..];
            let boundary_after = !after
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            if boundary_before
                && boundary_after
                && !before.contains("cgroup")
                && !before.ends_with("Snapshot ")
            {
                versions.push(format!("{before}v{digits}"));
            }
        }
        cursor = at + 1;
    }
    assert!(
        versions.is_empty(),
        "TRIPWIRE FIRED: docs/USER_GUIDE.md carries the version-shaped token(s) \
         {versions:?} -- the guide names the CURRENT wire version and nothing else; the \
         release history lives in CHANGELOG.md"
    );

    // ONE current number, everywhere: the snapshot wire version is named
    // exactly once, so a reader never meets two claims of it.
    let claims = guide.matches("Snapshot v").count();
    assert_eq!(
        claims, 1,
        "TRIPWIRE FIRED: docs/USER_GUIDE.md names the snapshot wire version {claims} times -- \
         ONE current number, everywhere (the snapshot tripwire pins WHICH version it is)"
    );
}

/// GitHub-slug of a heading, matching github-slugger: lowercase, drop
/// every character that is not a letter, digit, `_`, `-` or space, then
/// replace each space with `-`. Verified against the rendered anchors of
/// this repo (`&` in a heading yields a double dash: "API & Cost" →
/// `api--cost-quick-reference`).
fn github_slug(heading: &str) -> String {
    let mut out = String::new();
    for ch in heading.trim().to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-' || ch == ' ' {
            out.push(ch);
        }
    }
    out.replace(' ', "-")
}

/// Every internal anchor link in the guide — and every cross-document
/// `USER_GUIDE.md#…` link from README and BENCHMARKS — must resolve to a
/// heading that exists in docs/USER_GUIDE.md. The quick-diagnosis table
/// and the "why the shape" prose are full of `#anchors`; one renamed
/// heading must break the test, not silently rot into a dead link.
#[test]
fn test_guide_anchors_resolve_to_headings() {
    let guide = read_doc("docs/USER_GUIDE.md");
    let slugs: std::collections::BTreeSet<String> = guide
        .lines()
        .filter(|line| line.starts_with('#'))
        .map(|line| github_slug(line.trim_start_matches('#')))
        .collect();
    assert!(
        slugs.len() >= 20,
        "only {} heading slugs parsed from docs/USER_GUIDE.md — heading \
         extraction broke and this oracle is going vacuously green",
        slugs.len()
    );

    let mut checked = 0usize;
    let mut scan = |doc: &str, text: &str| {
        let mut rest = text;
        while let Some(pos) = rest.find("](#") {
            let tail = &rest[pos + 3..];
            let end = tail
                .find(')')
                .unwrap_or_else(|| panic!("{doc}: unterminated anchor link"));
            let anchor = &tail[..end];
            assert!(
                slugs.contains(anchor),
                "TRIPWIRE FIRED: {doc} links to dead anchor '#{anchor}' — \
                 no heading in docs/USER_GUIDE.md renders that slug; \
                 rename the link or restore the heading"
            );
            checked += 1;
            rest = &tail[end + 1..];
        }
    };

    scan("docs/USER_GUIDE.md", &guide);
    for doc in ["README.md", "BENCHMARKS.md"] {
        let text = read_doc(doc);
        // only guide-targeting links: keep the fragment after the path
        let mut rest = text.as_str();
        while let Some(pos) = rest.find("docs/USER_GUIDE.md#") {
            let tail = &rest[pos + "docs/USER_GUIDE.md#".len()..];
            let end = tail
                .find([')', ' ', '"'])
                .unwrap_or_else(|| panic!("{doc}: unterminated guide anchor link"));
            let anchor = &tail[..end];
            assert!(
                slugs.contains(anchor),
                "TRIPWIRE FIRED: {doc} links to dead guide anchor '#{anchor}' — \
                 no heading in docs/USER_GUIDE.md renders that slug; \
                 rename the link or restore the heading"
            );
            checked += 1;
            rest = &tail[end + 1..];
        }
    }
    assert!(
        checked >= 10,
        "only {checked} anchors were checked — the link scan broke and \
         a green result here means nothing"
    );
}

// ── Storm evidence oracle ───────────────────────────────────────────────
//
// Every storm digit in BENCHMARKS.md is re-derived here from the committed
// artifact, and the doc line must match byte for byte. This lives in code
// rather than in a reviewer's eye because a report copied out of `target/`
// and a prose sentence drift the moment one lane is re-run, and the failure
// mode is a published benchmark nobody can reproduce.
//
// No JSON crate: the dev graph stays dependency-free, and the subset needed
// here (objects, arrays, scalars) is a few dozen lines. The reader is
// SCOPED — `field` looks inside one object, never the whole file — because
// `dispatch_us`, `samples`, `p50` and `final_generation` each appear once in
// the aggregate and once per lane. A first-occurrence reader would answer an
// aggregate question with lane 0's number and never say so.

/// Byte span of one value inside an artifact.
#[derive(Clone, Copy)]
struct Span {
    start: usize,
    end: usize,
}

struct StormDoc {
    path: String,
    text: String,
}

fn storm_skip_ws(t: &str, mut i: usize) -> usize {
    let b = t.as_bytes();
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

/// Index just past the closing quote of the string starting at `open`.
fn storm_string_end(t: &str, open: usize) -> usize {
    let b = t.as_bytes();
    let mut i = open + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return i + 1,
            _ => i += 1,
        }
    }
    panic!("unterminated JSON string at byte {open}")
}

/// Exclusive end of the value starting at `start` (which is not whitespace).
fn storm_value_end(t: &str, start: usize) -> usize {
    let b = t.as_bytes();
    let open = b[start];
    if open == b'"' {
        return storm_string_end(t, start);
    }
    if open == b'{' || open == b'[' {
        let close = if open == b'{' { b'}' } else { b']' };
        let mut i = start + 1;
        while i < b.len() {
            let c = b[i];
            if c == b'"' {
                i = storm_string_end(t, i);
            } else if c == b'{' || c == b'[' {
                i = storm_value_end(t, i);
            } else if c == close {
                return i + 1;
            } else {
                i += 1;
            }
        }
        panic!("unbalanced JSON container at byte {start}");
    }
    let mut i = start;
    while i < b.len()
        && !matches!(
            b[i],
            b',' | b'}' | b']' | b':' | b' ' | b'\t' | b'\r' | b'\n'
        )
    {
        i += 1;
    }
    i
}

/// `12345` -> `12,345`, the grouping every storm token uses.
fn storm_group(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Fixed point, half-away-from-zero, grouped integer part. `f64::round` is
/// the whole point: .NET `Math.Round` and Python `round()` are banker's
/// rounding, so a tie such as 74.25 % reads 74.2 there and 74.3 here. The
/// harness prints one thing and this file must quote the same thing.
fn storm_fixed(value: f64, dp: usize) -> String {
    let scale = 10f64.powi(dp as i32);
    let scaled = (value * scale).round();
    let neg = scaled < 0.0;
    let mag = scaled.abs() as u64;
    let whole = mag / scale as u64;
    let frac = mag % scale as u64;
    let body = if dp == 0 {
        storm_group(whole)
    } else {
        format!("{}.{:0>width$}", storm_group(whole), frac, width = dp)
    };
    if neg && mag > 0 {
        format!("-{body}")
    } else {
        body
    }
}

/// A growth of zero reads `+0`: the sign is the claim that the window moved.
fn storm_signed(value: f64, dp: usize) -> String {
    let body = storm_fixed(value, dp);
    if body.starts_with('-') {
        body
    } else {
        format!("+{body}")
    }
}

fn storm_bounds(values: &[f64]) -> (f64, f64) {
    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;
    for v in values {
        if *v < lo {
            lo = *v;
        }
        if *v > hi {
            hi = *v;
        }
    }
    (lo, hi)
}

/// `311.1…318.3 µs`, or a single value when every lane reads the same.
fn storm_range(values: &[f64], dp: usize, unit: &str) -> String {
    let (lo, hi) = storm_bounds(values);
    let (a, b) = (storm_fixed(lo, dp), storm_fixed(hi, dp));
    if a == b {
        format!("{a}{unit}")
    } else {
        format!("{a}…{b}{unit}")
    }
}

fn storm_signed_range(values: &[f64], dp: usize, unit: &str) -> String {
    let (lo, hi) = storm_bounds(values);
    let (a, b) = (storm_signed(lo, dp), storm_signed(hi, dp));
    if a == b {
        format!("{a}{unit}")
    } else {
        format!("{a}…{b}{unit}")
    }
}

/// `10,000 (100.0%)`, or a bare `0` — an empty bucket is a fact, not a rate.
fn storm_cell(count: u64, total: u64) -> String {
    if count == 0 {
        return "0".to_string();
    }
    let pct = 100.0 * count as f64 / total as f64;
    format!("{} ({}%)", storm_group(count), storm_fixed(pct, 1))
}

/// Band edges, identical to `HIST_BUCKETS` / `$histBuckets` in the harnesses.
const STORM_BANDS: [u64; 8] = [50, 100, 200, 500, 1000, 2000, 5000, 10000];

/// `(artifact, table row label, prose label)`
const STORM_RUNS: [(&str, &str, &str); 3] = [
    (
        "docs/evidence/2026-10-31_multi_lineage_armedhold_report.json",
        "`-ArmedHold`",
        "armed-hold",
    ),
    (
        "docs/evidence/2026-10-31_multi_lineage_freerun_report.json",
        "`-Aggressive` (free-running)",
        "free-running",
    ),
    (
        "docs/evidence/2026-10-31_multi_lineage_saturation_report.json",
        "`-ArmedHold` at 8 lanes",
        "saturated",
    ),
];

/// `(artifact, row label, which storm the pool example ran)`
const POOL_RUNS: [(&str, &str, &str); 3] = [
    (
        "docs/evidence/2026-10-30_pool_stress_report.json",
        "`supervisor_pool_stress`",
        "pool",
    ),
    (
        "docs/evidence/2026-10-30_pool_lease_stress_report.json",
        "`supervisor_pool_stress_lease`",
        "lease",
    ),
    (
        "docs/evidence/2026-10-30_pool_mixed_stress_report.json",
        "`supervisor_pool_stress_mixed`",
        "mixed",
    ),
];

impl StormDoc {
    fn load(path: &str) -> StormDoc {
        // Windows PowerShell writes its report with a BOM; it is not JSON.
        let text = read_doc(path).trim_start_matches('\u{feff}').to_string();
        StormDoc {
            path: path.to_string(),
            text,
        }
    }

    fn byte(&self, i: usize) -> u8 {
        *self
            .text
            .as_bytes()
            .get(i)
            .unwrap_or_else(|| panic!("{}: JSON ended at byte {i}", self.path))
    }

    fn expect(&self, i: usize, want: u8) {
        if self.byte(i) != want {
            panic!(
                "{}: expected `{}` at byte {i}, found `{}` — the report shape \
                 changed; refresh docs/evidence and this oracle together",
                self.path,
                want as char,
                self.byte(i) as char
            );
        }
    }

    fn root(&self) -> Span {
        let start = storm_skip_ws(&self.text, 0);
        self.expect(start, b'{');
        Span {
            start,
            end: storm_value_end(&self.text, start),
        }
    }

    fn slice(&self, s: Span) -> &str {
        &self.text[s.start..s.end]
    }

    fn members(&self, obj: Span) -> Vec<(String, Span)> {
        let mut out = Vec::new();
        let mut i = storm_skip_ws(&self.text, obj.start + 1);
        if self.byte(i) == b'}' {
            return out;
        }
        loop {
            self.expect(i, b'"');
            let key_end = storm_string_end(&self.text, i);
            let key = self.text[i + 1..key_end - 1].to_string();
            i = storm_skip_ws(&self.text, key_end);
            self.expect(i, b':');
            let value = storm_skip_ws(&self.text, i + 1);
            let end = storm_value_end(&self.text, value);
            out.push((key, Span { start: value, end }));
            i = storm_skip_ws(&self.text, end);
            match self.byte(i) {
                b',' => i = storm_skip_ws(&self.text, i + 1),
                b'}' => break,
                other => panic!(
                    "{}: expected `,` or `}}` at byte {i}, found `{}`",
                    self.path, other as char
                ),
            }
        }
        out
    }

    fn items(&self, arr: Span) -> Vec<Span> {
        let mut out = Vec::new();
        let mut i = storm_skip_ws(&self.text, arr.start + 1);
        if self.byte(i) == b']' {
            return out;
        }
        loop {
            let value = storm_skip_ws(&self.text, i);
            let end = storm_value_end(&self.text, value);
            out.push(Span { start: value, end });
            i = storm_skip_ws(&self.text, end);
            match self.byte(i) {
                b',' => i = storm_skip_ws(&self.text, i + 1),
                b']' => break,
                other => panic!(
                    "{}: expected `,` or `]` at byte {i}, found `{}`",
                    self.path, other as char
                ),
            }
        }
        out
    }

    fn field(&self, obj: Span, key: &str) -> Span {
        self.members(obj)
            .into_iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
            .unwrap_or_else(|| {
                panic!(
                    "{}: this object has no key `{key}`. The harness report \
                     shape changed; refresh docs/evidence and this oracle \
                     together, never the docs alone.",
                    self.path
                )
            })
    }

    fn nested(&self, obj: Span, outer: &str, key: &str) -> Span {
        self.field(self.field(obj, outer), key)
    }

    fn num(&self, s: Span) -> f64 {
        self.slice(s).parse::<f64>().unwrap_or_else(|err| {
            panic!(
                "{}: `{}` is not a number ({err}) — the report is corrupt or truncated",
                self.path,
                self.slice(s)
            )
        })
    }

    fn usz(&self, s: Span) -> u64 {
        self.slice(s).parse::<u64>().unwrap_or_else(|err| {
            panic!(
                "{}: `{}` is not an integer ({err}) — a count key was asked for a fractional value",
                self.path,
                self.slice(s)
            )
        })
    }

    fn flag(&self, s: Span) -> bool {
        match self.slice(s) {
            "true" => true,
            "false" => false,
            other => panic!("{}: `{other}` is neither true nor false", self.path),
        }
    }

    fn text_of(&self, s: Span) -> String {
        let raw = self.slice(s);
        if raw == "null" {
            return String::new();
        }
        raw[1..raw.len() - 1].to_string()
    }

    fn is_null(&self, s: Span) -> bool {
        self.slice(s) == "null"
    }

    /// One number per lane, out of `outer.key`.
    fn per_lane(&self, lanes: &[Span], outer: &str, key: &str) -> Vec<f64> {
        lanes
            .iter()
            .map(|l| {
                if outer.is_empty() {
                    self.num(self.field(*l, key))
                } else {
                    self.num(self.nested(*l, outer, key))
                }
            })
            .collect()
    }

    fn sum_per_lane(&self, lanes: &[Span], outer: &str, key: &str) -> u64 {
        lanes
            .iter()
            .map(|l| {
                if outer.is_empty() {
                    self.usz(self.field(*l, key))
                } else {
                    self.usz(self.nested(*l, outer, key))
                }
            })
            .sum()
    }
}

/// Fail with the artifact, the expected line and the rule, never a bare assert.
fn storm_assert_line(doc: &str, line: &str, artifact: &str, kind: &str) {
    let want = line.trim();
    assert!(
        doc.lines().any(|have| have.trim() == want),
        "TRIPWIRE FIRED: BENCHMARKS.md carries no {kind} line matching {artifact}.\n  \
         expected: {want}\n  \
         Every storm number has exactly one source: the committed report. Re-run the \
         storm, refresh the artifact, regenerate the doc from it — never the artifact \
         from the doc.",
    );
}

fn storm_assert_token(doc: &str, token: &str, artifact: &str) {
    assert!(
        doc.contains(token),
        "TRIPWIRE FIRED: BENCHMARKS.md lost the token '{token}' that {artifact} still \
         carries. Refresh the artifact, then update every storm citation to the \
         artifact value.",
    );
}

/// The termination-storm tables in BENCHMARKS.md quote the committed
/// multi-lineage reports. Every headline token, per-lane range, band count,
/// machine-identity fragment and rescue counter is re-derived from the
/// artifact here, and the artifact is checked against itself first: a doc
/// that quotes a self-inconsistent report is broken twice over.
#[test]
fn test_storm_tables_match_committed_reports() {
    // The storm reports are NOT published: without them this oracle has
    // nothing to re-derive, so it SKIPS instead of pretending to have
    // checked the tables.
    if STORM_RUNS.iter().any(|(path, _, _)| evidence_absent(path)) {
        return;
    }
    let bench_doc = read_doc("BENCHMARKS.md");
    // The reports are not published, so the doc does not link them: the
    // FIGURES and the COMMANDS are public, the raw evidence is not. The
    // numbers below are still re-derived from the artifact, here, where
    // the artifact exists.
    let mut checked = 0usize;

    for (path, row_label, run_label) in STORM_RUNS {
        let doc = StormDoc::load(path);
        let root = doc.root();

        assert_eq!(
            doc.text_of(doc.field(root, "verdict")),
            "PASS",
            "{path}: committed evidence must carry a PASS verdict"
        );
        assert_eq!(
            doc.usz(doc.field(root, "report_schema")),
            2,
            "{path}: report_schema is not 2, so the disjoint `band_*` keys \
             this oracle reads are not the keys the harness writes"
        );
        assert_eq!(doc.text_of(doc.field(root, "model")), "multi_lineage");
        assert_eq!(
            doc.text_of(doc.nested(root, "system", "profile")),
            "release",
            "{path}: a storm figure quoted in BENCHMARKS.md must come from a release build"
        );
        checked += 1;

        // The battery itself: every gate green, and exactly as many gates as
        // the harness writes (11 per lane under -ArmedHold, 10 without the
        // ambush-rate gate, plus 4 or 3 aggregates).
        let armed = doc.flag(doc.field(root, "armed_hold"));
        let lanes = doc.items(doc.field(root, "lanes"));
        let checks = doc.items(doc.field(root, "checks"));
        let per_lane = if armed { 11 } else { 10 };
        let aggregate = if armed { 4 } else { 3 };
        assert_eq!(
            checks.len(),
            lanes.len() * per_lane + aggregate,
            "{path}: {}/{} checks is not lanes x {per_lane} + {aggregate} — a lane \
             gate was added or dropped without moving this oracle",
            checks.len(),
            lanes.len()
        );
        let red: Vec<String> = checks
            .iter()
            .filter(|c| !doc.flag(doc.field(**c, "ok")))
            .map(|c| doc.text_of(doc.field(*c, "name")))
            .collect();
        assert!(
            red.is_empty(),
            "{path}: {red:?} are red in the artifact, so no doc may quote it"
        );
        let readable = checks
            .iter()
            .filter(|c| {
                doc.text_of(doc.field(**c, "name"))
                    .ends_with("resource window readable")
            })
            .count();
        assert_eq!(
            readable,
            lanes.len(),
            "{path}: only {readable} of {} lanes report a readable resource window",
            lanes.len()
        );
        // The count formula cannot say *which* gate the harness wrote, so name
        // the shape gate: a lane that silently lost `-ArmedHold` would still
        // emit the right number of checks, and armed-hold is the row the
        // benchmarks quote.
        let shape = checks
            .iter()
            .filter(|c| {
                doc.text_of(doc.field(**c, "name"))
                    .ends_with("armed_hold matches flag")
            })
            .count();
        assert_eq!(
            shape,
            lanes.len(),
            "{path}: only {shape} of {} lanes carry the `armed_hold matches flag` gate — \
             the harness stopped stamping the shape it actually ran",
            lanes.len()
        );

        let kills_per_line = doc.usz(doc.field(root, "kills_per_line"));
        let total = doc.usz(doc.field(root, "kills_completed"));
        assert_eq!(doc.usz(doc.field(root, "lines")), lanes.len() as u64);
        assert_eq!(
            doc.usz(doc.field(root, "kills_requested")),
            total,
            "{path}: a lane ended short of its dispatch count"
        );
        assert_eq!(doc.usz(doc.nested(root, "dispatch_us", "count")), total);

        let killed = doc.sum_per_lane(&lanes, "", "killed");
        assert_eq!(
            killed, total,
            "{path}: the lanes do not account for every kill"
        );
        assert_eq!(
            doc.sum_per_lane(&lanes, "", "stale"),
            0,
            "{path}: a killer shot a recycled pid"
        );
        assert_eq!(doc.usz(doc.nested(root, "killers_saw", "stale")), 0);
        for key in ["duplicates", "retries", "miss_polls"] {
            assert_eq!(
                doc.sum_per_lane(&lanes, "", key),
                doc.usz(doc.field(doc.field(root, "killers_saw"), key)),
                "{path}: aggregate `{key}` is not the sum over lanes"
            );
        }
        // The root bucket is `clean_escape`; the lane bucket is `escape`.
        // Reading one name for both is how a doc ends up quoting a number
        // the harness never wrote.
        for (aggregate, lane_key) in [
            ("true_ambush", "true_ambush"),
            ("clean_escape", "escape"),
            ("stillborn", "stillborn"),
        ] {
            assert_eq!(
                doc.sum_per_lane(&lanes, "classification", lane_key),
                doc.usz(doc.field(root, aggregate)),
                "{path}: the aggregate `{aggregate}` bucket is not the sum of the lanes"
            );
        }
        assert_eq!(
            doc.sum_per_lane(&lanes, "report", "tokens_rescued"),
            doc.usz(doc.field(root, "tokens_rescued")),
            "{path}: tokens_rescued drifted from the lanes that earned them"
        );

        // Rescue accounting is a partition of the kills, not a tally: a token
        // is rescued exactly when the death landed in the armed window, and
        // everything else left through the normal settle path. Together these
        // two equalities are why a high ambush rate cannot be manufactured by
        // dropping tokens — an unsettled kill reads as a missing rescue.
        let rescued = doc.usz(doc.field(root, "tokens_rescued"));
        let settles = doc.usz(doc.field(root, "clean_settles"));
        let ambush = doc.usz(doc.field(root, "true_ambush"));
        assert_eq!(
            rescued, ambush,
            "{path}: {rescued} tokens rescued against {ambush} kills classified as true ambush"
        );
        assert_eq!(
            rescued + settles,
            total,
            "{path}: `tokens_rescued` + `clean_settles` = {} is not the {total} kills completed",
            rescued + settles
        );
        storm_assert_token(
            &bench_doc,
            &format!(
                "`tokens_rescued` {} of {} kills, `clean_settles` {}",
                storm_group(rescued),
                storm_group(total),
                storm_group(settles)
            ),
            path,
        );

        let buckets = doc.field(root, "dispatch_histogram_us");
        let mut band_sum = doc.usz(doc.field(buckets, "band_above_10000"));
        for band in STORM_BANDS {
            band_sum += doc.usz(doc.field(buckets, &format!("band_{band}")));
        }
        assert_eq!(
            band_sum, total,
            "{path}: the nine disjoint bands sum to {band_sum}, not to the {total} kills dispatched"
        );

        let samples = doc.per_lane(&lanes, "resources", "samples");
        let drops = doc.per_lane(&lanes, "resources", "sample_drops");
        let handles_last = doc.per_lane(&lanes, "resources", "handles_last");
        let growth = doc.per_lane(&lanes, "resources", "private_growth_mb");
        let handle_growth = doc.per_lane(&lanes, "resources", "handles_growth");
        let p50 = doc.per_lane(&lanes, "dispatch_us", "p50");
        let p99 = doc.per_lane(&lanes, "dispatch_us", "p99");
        let generations = doc.per_lane(&lanes, "report", "final_generation");
        let exits = doc.per_lane(&lanes, "", "supervisor_exit");

        for (index, lane) in lanes.iter().enumerate() {
            assert_eq!(doc.usz(doc.field(*lane, "index")), index as u64);
            assert_eq!(
                doc.usz(doc.field(*lane, "killed")),
                kills_per_line,
                "{path}: lane {index} reaped a different count than it dispatched"
            );
            assert_eq!(doc.usz(doc.field(*lane, "stale")), 0);
            assert!(
                handles_last[index] > 0.0,
                "{path}: lane {index} published a 0 handle count — the fabricated \
                 reading that fakes a leak drop"
            );
            assert!(
                samples[index] >= 20.0,
                "{path}: lane {index} has {} samples, too few to call its window readable",
                samples[index]
            );
            assert!(
                drops[index] < samples[index],
                "{path}: lane {index} dropped {} of {} polls",
                drops[index],
                samples[index]
            );
            assert_eq!(
                exits[index], 0.0,
                "{path}: lane {index} supervisor exited nonzero"
            );
            let card = doc.field(*lane, "report");
            assert!(
                doc.is_null(doc.field(*lane, "error")),
                "{path}: lane {index} killer reported an error"
            );
            assert!(!doc.flag(doc.field(*lane, "stalled")));
            assert_eq!(doc.usz(doc.field(card, "misclassified_stillborn")), 0);
            assert_eq!(
                generations[index] as u64,
                kills_per_line + 1,
                "{path}: lane {index} bumped its generation {} times for {kills_per_line} deaths",
                generations[index] as u64 - 1
            );
            assert_eq!(
                doc.usz(doc.field(card, "ambush_kills"))
                    + doc.usz(doc.field(card, "escape_kills"))
                    + doc.usz(doc.field(card, "stillborn_kills")),
                doc.usz(doc.field(card, "target_kills")),
                "{path}: lane {index} buckets do not conserve kills"
            );
        }
        if armed {
            let pct = 100.0 * doc.usz(doc.field(root, "true_ambush")) as f64 / total as f64;
            assert!(
                pct >= doc.num(doc.field(root, "min_ambush_pct")),
                "{path}: an armed-hold artifact only proves rescue if it clears its own ambush gate"
            );
        }
        checked += 5;

        // ── the table row, rebuilt from the artifact
        let dispatch = doc.field(root, "dispatch_us");
        let row = format!(
            "| {row_label} | {} × {} | {} s | {} / {} | {} / {} / {} µs | {} | {} | {} |",
            doc.usz(doc.field(root, "lines")),
            storm_group(kills_per_line),
            storm_fixed(doc.num(doc.field(root, "duration_ms")) / 1000.0, 2),
            storm_fixed(doc.num(doc.field(root, "rate_per_sec")), 1),
            storm_fixed(doc.num(doc.field(root, "peak_rate_per_sec")), 1),
            storm_fixed(doc.num(doc.field(dispatch, "p50")), 1),
            storm_fixed(doc.num(doc.field(dispatch, "p99")), 1),
            storm_fixed(doc.num(doc.field(dispatch, "max")), 0),
            storm_cell(doc.usz(doc.field(root, "true_ambush")), total),
            storm_cell(doc.usz(doc.field(root, "clean_escape")), total),
            storm_cell(doc.usz(doc.field(root, "stillborn")), total),
        );
        storm_assert_line(&bench_doc, &row, path, "mode");

        // ── the per-lane bullet, its band line and its killer counters
        let mut parts: Vec<String> = Vec::new();
        let mut prev = 0u64;
        for band in STORM_BANDS {
            let count = doc.usz(doc.field(buckets, &format!("band_{band}")));
            parts.push(format!("{prev}-{band}: {}", storm_group(count)));
            prev = band;
        }
        parts.push(format!(
            ">{prev}: {}",
            storm_group(doc.usz(doc.field(buckets, "band_above_10000")))
        ));
        let band_line = parts.join(" | ");
        let killers = doc.field(root, "killers_saw");
        let bullet = format!(
            "- **{run_label}** ({} lineages × {} kills, wall {} s) — per-lane dispatch p50 {}, p99 {}; private-memory growth {}; handle growth {}; samples {} per lane with {} dropped reads; `final_generation` {} = kills + 1; `supervisor_exit` {}.",
            doc.usz(doc.field(root, "lines")),
            storm_group(kills_per_line),
            storm_fixed(doc.num(doc.field(root, "duration_ms")) / 1000.0, 2),
            storm_range(&p50, 1, " µs"),
            storm_range(&p99, 1, " µs"),
            storm_signed_range(&growth, 2, " MB"),
            storm_signed_range(&handle_growth, 0, ""),
            storm_range(&samples, 0, ""),
            storm_range(&drops, 0, ""),
            storm_range(&generations, 0, ""),
            storm_range(&exits, 0, ""),
        );
        storm_assert_line(&bench_doc, &bullet, path, "per-lane detail");
        storm_assert_line(
            &bench_doc,
            &format!(
                "Bands (µs, disjoint, sum {}): {band_line}.",
                storm_group(total)
            ),
            path,
            "band count",
        );
        storm_assert_line(
            &bench_doc,
            &format!(
                "Killer counters: {} stale pids, {} duplicate pid-file reads, {} retries, {} pid-miss polls across {} lineages.",
                storm_group(doc.usz(doc.field(killers, "stale"))),
                storm_group(doc.usz(doc.field(killers, "duplicates"))),
                storm_group(doc.usz(doc.field(killers, "retries"))),
                storm_group(doc.usz(doc.field(killers, "miss_polls"))),
                doc.usz(doc.field(root, "lines")),
            ),
            path,
            "killer counter",
        );

        // ── the machine identity, read out of the artifact's system block
        let system = doc.field(root, "system");
        let caption = format!(
            "{}, {} physical / {} logical cores, {} build {}, {}, PowerShell {}, {} profile",
            doc.text_of(doc.field(system, "cpu_name")),
            doc.usz(doc.field(system, "physical_cores")),
            doc.usz(doc.field(system, "logical_cores")),
            doc.text_of(doc.field(system, "os_caption")),
            doc.text_of(doc.field(system, "os_build")),
            doc.text_of(doc.field(system, "rustc")),
            doc.text_of(doc.field(system, "ps_version")),
            doc.text_of(doc.field(system, "profile")),
        );
        storm_assert_token(&bench_doc, &caption, path);
        checked += 4;
    }

    // The prose that explains the schema has to carry the schema, and the
    // gates this oracle counts by name have to be named in the doc: a bump to
    // `report_schema: 3` that leaves the sentence saying 2 describes a report
    // no harness writes, and a renamed lane gate would silently drop out of
    // the count above.
    storm_assert_token(&bench_doc, "report_schema: 2", "the harness paragraph");
    for gate in ["resource window readable", "sample_drops", "band_200"] {
        storm_assert_token(&bench_doc, gate, "the sampler-coherence paragraph");
    }

    assert!(
        checked >= STORM_RUNS.len() * 10,
        "only {checked} of the {} storm checks ran — the loop broke early, and a \
         green result here would mean nothing",
        STORM_RUNS.len() * 12
    );
}

/// The pool storm runs the same kill/reap loop inside one pool process. Its
/// report is a single line of counters, so the whole doc row is pinned.
#[test]
fn test_pool_storm_tables_match_committed_reports() {
    // The pool reports are NOT published: without them this oracle has
    // nothing to re-derive, so it SKIPS instead of pretending.
    if POOL_RUNS.iter().any(|(path, _, _)| evidence_absent(path)) {
        return;
    }
    let bench_doc = read_doc("BENCHMARKS.md");
    for (path, label, mode) in POOL_RUNS {
        let doc = StormDoc::load(path);
        let root = doc.root();
        let lanes = doc.usz(doc.field(root, "lanes"));
        let reaped = doc.usz(doc.field(root, "reaped"));
        let ambush = doc.usz(doc.field(root, "ambush"));
        let escape = doc.usz(doc.field(root, "escape"));
        let stillborn = doc.usz(doc.field(root, "stillborn"));
        let deadlocks = doc.usz(doc.field(root, "deadlocks"));

        assert!(
            doc.flag(doc.field(root, "conserved")),
            "{path}: the pool report is not conserved"
        );
        let breaks = doc.usz(doc.field(root, "conservation_breaks"));
        assert_eq!(
            breaks, 0,
            "{path}: accounting drifted {breaks} times mid-storm"
        );
        assert_eq!(
            doc.usz(doc.field(root, "token_lane_mismatch")),
            0,
            "{path}: a token was accounted to the wrong lane"
        );
        assert_eq!(
            ambush + escape + stillborn + deadlocks,
            reaped,
            "{path}: the four buckets do not sum to the {reaped} reaps"
        );
        assert_eq!(
            doc.usz(doc.field(root, "rescued")),
            ambush,
            "{path}: rescued != ambush"
        );
        assert_eq!(
            doc.usz(doc.field(root, "tokens_seen")),
            ambush,
            "{path}: a token was seen without an armed kill"
        );
        let generations = doc.items(doc.field(root, "final_generation"));
        assert_eq!(generations.len(), lanes as usize);
        for g in &generations {
            assert_eq!(
                doc.usz(*g),
                reaped / lanes + 1,
                "{path}: a lane bumped {} times for {} deaths",
                doc.usz(*g),
                reaped / lanes
            );
        }
        match mode {
            "lease" => {
                assert_eq!(doc.usz(doc.field(root, "lease_kills")), reaped);
                assert_eq!(
                    stillborn, reaped,
                    "{path}: a heartbeat proves the pipe, not a settlement"
                );
                assert!(
                    doc.usz(doc.field(root, "monitor_checks")) > 0,
                    "{path}: the monitor never read the pool during the storm"
                );
                assert!(!doc.flag(doc.field(root, "deadlock")));
                storm_assert_token(
                    &bench_doc,
                    &storm_group(doc.usz(doc.field(root, "monitor_checks"))),
                    path,
                );
            }
            "mixed" => {
                assert!(
                    doc.flag(doc.field(root, "deadlock")),
                    "{path}: the orphan leg must be named as a deadlock, not hidden in a rescue"
                );
                assert_eq!(deadlocks, reaped / lanes);
                assert_eq!(doc.usz(doc.field(root, "lease_kills")), 0);
            }
            _ => {
                assert_eq!(deadlocks, 0);
                assert_eq!(
                    ambush, reaped,
                    "{path}: every kill should land after the arm proof"
                );
                assert_eq!(doc.usz(doc.field(root, "lease_kills")), 0);
                assert_eq!(doc.usz(doc.field(root, "monitor_checks")), 0);
            }
        }

        let gens = generations
            .iter()
            .map(|g| doc.usz(*g).to_string())
            .collect::<Vec<String>>()
            .join(", ");
        let row = format!(
            "| {label} | {lanes} | {reaped} | {} | {ambush} / {escape} / {stillborn} | {deadlocks} | `conserved: true`, {breaks} breaks | {} ms |",
            storm_group(doc.usz(doc.field(root, "rescued"))),
            storm_group(doc.usz(doc.field(root, "wall_ms"))),
        );
        storm_assert_line(&bench_doc, &row, path, "pool");
        storm_assert_token(&bench_doc, &format!("[{gens}]"), path);
    }
}

/// Top-level keys of a report payload, read as the indentation the harness
/// writes: four spaces inside the PowerShell literal, eight inside the
/// Python dict. Nested payloads sit deeper, so their keys never enter.
fn storm_payload_keys(
    src: &str,
    marker: &str,
    stop: &str,
    key_of: fn(&str) -> Option<String>,
) -> Vec<String> {
    let at = src.find(marker).unwrap_or_else(|| {
        panic!(
            "harness lost the report payload `{marker}` — this parity tripwire is \
             the only thing that keeps one oracle able to read both artifacts"
        )
    });
    let mut out = Vec::new();
    for line in src[at + marker.len()..].split('\n').skip(1) {
        let bare = line.trim_end();
        if bare.starts_with(stop) {
            break;
        }
        if let Some(key) = key_of(bare) {
            out.push(key);
        }
    }
    out
}

fn ps_key(line: &str) -> Option<String> {
    let rest = line.strip_prefix("    ")?;
    if rest.starts_with(' ') || rest.starts_with('#') || rest.is_empty() {
        return None;
    }
    let name = rest.split_whitespace().next()?;
    rest[name.len()..]
        .trim_start()
        .starts_with('=')
        .then(|| name.to_string())
}

fn py_key(line: &str) -> Option<String> {
    let rest = line.strip_prefix("        \"")?;
    let name = rest.split("\":").next()?;
    if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        Some(name.to_string())
    } else {
        None
    }
}

/// The two harnesses must publish one schema. An oracle that reads a Windows
/// report and a POSIX report by different keys is not one oracle, and the
/// first asymmetry to appear will be the one nobody notices.
#[test]
fn test_storm_harnesses_publish_one_report_schema() {
    let ps = read_doc("scripts/stress_multi_lineage.ps1");
    let py = read_doc("scripts/stress_multi_lineage.py");

    let ps_keys = storm_payload_keys(&ps, "$reportDoc = [ordered]@{", "}", ps_key);
    let py_keys = storm_payload_keys(&py, "report_doc = {", "    }", py_key);
    assert!(
        ps_keys.len() >= 25,
        "only {} PowerShell report keys parsed — the payload reflowed and this \
         tripwire now reads nothing",
        ps_keys.len()
    );
    assert!(
        py_keys.len() >= 25,
        "only {} Python report keys parsed — the payload reflowed and this \
         tripwire now reads nothing",
        py_keys.len()
    );
    let shared = ps_keys.len().min(py_keys.len());
    assert_eq!(
        ps_keys,
        &py_keys[..shared],
        "the two harnesses emit different top-level report keys; one oracle has \
         to read both artifacts"
    );
    assert_eq!(
        py_keys[shared..].join(","),
        "platform,kills_dispatched,fd_sampling",
        "Python-only report keys must stay exactly the POSIX extras, appended \
         after the shared set (got {:?})",
        &py_keys[shared..]
    );

    // Band keys are disjoint counts, not running totals. The rename away from
    // `le_*` is part of report_schema 2, so neither harness may drift back.
    for (name, src) in [("ps1", &ps), ("py", &py)] {
        assert!(
            src.contains("band_") && !src.contains("le_{") && !src.contains("\"le_"),
            "{name}: the histogram keys are no longer the disjoint `band_*` set"
        );
    }
}

/// Both harnesses must gate the shape they ran. `-ArmedHold` / `--armed-hold`
/// reaches the worker as a CLI flag, and the report carries what the worker
/// actually stamped; without that gate a lane that silently lost the flag
/// still publishes a PASS under the armed-hold label, which is the row both
/// BENCHMARKS.md and the CI annotations quote. One emission site per harness:
/// a second site would double-count against `lanes x per_lane + aggregate`.
#[test]
fn test_both_storm_harnesses_gate_the_armed_hold_shape() {
    let ps = read_doc("scripts/stress_multi_lineage.ps1");
    let py = read_doc("scripts/stress_multi_lineage.py");

    assert_eq!(
        ps.match_indices("\"$tag armed_hold matches flag\"").count(),
        1,
        "the PowerShell storm harness no longer gates armed_hold exactly once per lane"
    );
    assert_eq!(
        py.match_indices("f\"{tag} armed_hold matches\"").count(),
        1,
        "the POSIX storm harness no longer gates armed_hold exactly once per lane"
    );
}

/// Every `.ps1` in `scripts/` must be pure ASCII. The CI runner reads a
/// BOM-less UTF-8 file as cp1252, where an em dash's third byte (`0x94`)
/// decodes as U+201D and a minus sign's (`0x92`) as U+2019 — quote characters
/// to the PowerShell parser. Local `Parser::ParseFile` cannot see this because
/// the local machine's ACP is UTF-8, so the law needs a gate that reads bytes
/// rather than lines.
#[test]
fn test_powershell_scripts_are_pure_ascii() {
    let mut files: Vec<_> = std::fs::read_dir("scripts")
        .expect("read scripts dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("ps1"))
        .collect();
    files.sort();
    assert!(
        files.len() >= 4,
        "only {} .ps1 scripts scanned — the sweep reads nothing if the layout moved",
        files.len()
    );

    let mut offenders: Vec<String> = Vec::new();
    for path in &files {
        let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let bad: Vec<(usize, u8)> = bytes
            .iter()
            .enumerate()
            .filter(|(_, b)| **b > 0x7F)
            .map(|(i, b)| (i + 1, *b))
            .collect();
        if !bad.is_empty() {
            offenders.push(format!(
                "{}: {} non-ASCII byte(s), first at offset {} ({:02X})",
                path.display(),
                bad.len(),
                bad[0].0,
                bad[0].1
            ));
        }
    }
    assert!(
        offenders.is_empty(),
        "PowerShell scripts carry non-ASCII bytes, which the cp1252 runner decodes as \
         quote characters: {offenders:?}"
    );
}

/// The release path has TWO flavors: a POSIX `.sh` and a Windows PowerShell
/// `.ps1`. Each flavor was previously seen only on its own OS -- the `.sh`
/// flavor on Linux, the `.ps1` flavor on Windows -- so a step added to one
/// and forgotten in the other stayed invisible until a release on the other
/// platform. The 0.9.0 release itself ran the `.sh` battery in a hand-ported
/// PowerShell copy, and that copy found two real bugs the POSIX flavor had
/// none of (a UTF-16 log from a PowerShell redirect, a case-insensitive
/// `FAIL` scan that read the semver summary as a gate failure).
///
/// The tripwire closes the class:
///
/// 1. Every release-path script has BOTH flavors on disk -- a missing twin
///    is a hole in one platform's release gate.
/// 2. The two release drivers publish the SAME fingerprint (the step list
///    and the lane count). CI compares the printed lines; this test compares
///    the sources, so the drift is caught before the release, not after it.
/// 3. The suite-count gate carries the SAME floor in both flavors. Two
///    floors are two truths, and the weaker one wins silently.
/// 4. The CI workflow actually runs the parity lane. A fingerprint nobody
///    compares is a comment.
#[test]
fn test_the_release_path_has_two_flavors_that_agree() {
    // 1. The twin pairs. Each entry is (POSIX, PowerShell).
    let pairs = [
        ("scripts/release.sh", "scripts/release.ps1"),
        (
            "scripts/check_release_tag.sh",
            "scripts/check_release_tag.ps1",
        ),
        (
            "scripts/check_test_count.sh",
            "scripts/check_test_count.ps1",
        ),
        (
            "scripts/release_gate_verdict.sh",
            "scripts/release_gate_verdict.ps1",
        ),
        ("scripts/bench_gate.sh", "scripts/bench_gate.ps1"),
    ];
    for (sh, ps) in pairs {
        for path in [sh, ps] {
            assert!(
                std::path::Path::new(path).exists(),
                "TRIPWIRE FIRED: {path} is gone -- the release path needs BOTH a POSIX \
                 and a PowerShell flavor, or one platform ships an ungated release."
            );
        }
    }

    // 2. The fingerprint both drivers publish.
    let fingerprint = |path: &str| -> String {
        let src = read_doc(path);
        let idx = src.find("PARITY: steps=").unwrap_or_else(|| {
            panic!("{path} publishes no PARITY fingerprint -- the two flavors cannot be compared")
        });
        let rest = &src[idx + "PARITY: ".len()..];
        // The POSIX flavor prints the line through `printf`, so the source
        // carries the escape `\n` before the closing quote; the fingerprint
        // itself ends at the escape. A backslash cannot occur inside the
        // fingerprint (letters, `=`, `,` and spaces only).
        let end = rest.find(['"', '\'', '\\', '\n']).unwrap_or(rest.len());
        rest[..end].trim().to_string()
    };
    let sh_fp = fingerprint("scripts/release.sh");
    let ps_fp = fingerprint("scripts/release.ps1");
    assert_eq!(
        sh_fp, ps_fp,
        "TRIPWIRE FIRED: the release flavors disagree -- .sh runs '{sh_fp}', .ps1 runs \
         '{ps_fp}'. One of them gained a step the other never executes."
    );
    assert!(
        sh_fp.contains("lanes=3"),
        "TRIPWIRE FIRED: the release fingerprint no longer names the three ignored lanes \
         ({sh_fp}) -- the lane count is the contract with the release lanes"
    );

    // 3. The suite-count floor, in both flavors.
    let sh = read_doc("scripts/check_test_count.sh");
    let ps = read_doc("scripts/check_test_count.ps1");
    let sh_floor = sh
        .lines()
        .find_map(|l| l.trim().strip_prefix("FLOOR="))
        .unwrap_or_else(|| panic!("scripts/check_test_count.sh has no FLOOR line"));
    let ps_floor = ps
        .lines()
        .find_map(|l| l.trim().strip_prefix("$Floor ="))
        .map(str::trim)
        .unwrap_or_else(|| panic!("scripts/check_test_count.ps1 has no $Floor line"));
    assert_eq!(
        sh_floor, ps_floor,
        "TRIPWIRE FIRED: the suite-count floors differ -- .sh wants {sh_floor}, .ps1 wants \
         {ps_floor}. The weaker floor wins silently."
    );

    // 4. CI compares the two fingerprints; a fingerprint nobody compares is
    //    a comment.
    let ci = read_doc(".github/workflows/ci.yml");
    assert!(
        ci.contains("Release Path Flavor Parity"),
        "TRIPWIRE FIRED: .github/workflows/ci.yml runs no release-path parity lane -- the \
         two flavors drift apart in silence again."
    );
}

/// The release LANES must RUN the targets they name.
///
/// The PowerShell flavor called its lane-argument parameter `$args` -- the
/// AUTOMATIC variable of a PowerShell function. The splat expanded to
/// nothing, so `cargo test --release` ran with NO target filter: the lane
/// log said "executed 874 tests" because the WHOLE suite ran, and the
/// stress lane never ran at all. The gate was green because the suite was
/// green -- a green gate that gates nothing.
///
/// Both flavors must now REQUIRE the lane to name its target, and both
/// must name the same three lanes.
#[test]
fn test_the_release_lanes_must_name_their_targets() {
    for path in ["scripts/release.sh", "scripts/release.ps1"] {
        let src = read_doc(path);
        assert!(
            src.contains("never ran"),
            "TRIPWIRE FIRED: {path} does not require the lane to NAME the target it \
             runs -- a lane whose arguments never reached cargo runs the whole \
             suite instead, and the log looks green."
        );
        for target in [
            "supervisor_pool_stress.rs",
            "supervisor_termination.rs",
            "rollback_guardrails.rs",
        ] {
            assert!(
                src.contains(target),
                "TRIPWIRE FIRED: {path} does not name the lane target '{target}' -- the \
                 lane cannot prove it ran the lane it was asked to run."
            );
        }
    }
}

/// F21: a wait for an event another thread produces is bounded by a
/// WALL-CLOCK deadline, never by a retry count. `yield_now` is a scheduler
/// hint, not a wait: a count-bounded spin can retire before the other thread
/// ever gets a timeslice, so it passes on an idle machine and fails under
/// parallel load — the 50-yield EOF wait in `tests/supervisor.rs` failed
/// exactly that way while every other run was green. Every `yield_now()` in
/// a test therefore needs either a deadline inside its own loop or an
/// explicit `F21:` marker saying why that yield is not a wait.
#[test]
fn test_waits_are_deadline_bounded_not_count_bounded() {
    // Spelled in pieces so this scanner never reads its own needle.
    let needle = ["yield_", "now()"].concat();
    let mut offenders: Vec<String> = Vec::new();

    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir("tests")
        .expect("read tests/ directory")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .collect();
    files.sort();

    for path in &files {
        let source = std::fs::read_to_string(path).expect("read test source");
        let lines: Vec<&str> = source.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if !line.contains(&needle) {
                continue;
            }
            // The enclosing loop: the nearest header above whose block still
            // contains this line. Indentation is the block boundary because
            // rustfmt owns the shape of this tree.
            let indent = wait_indent(line);
            let mut owner = None;
            for header in (0..i).rev() {
                let trimmed = lines[header].trim_start();
                let is_loop_header = trimmed.starts_with("for ")
                    || trimmed.starts_with("while ")
                    || trimmed.starts_with("loop {")
                    || trimmed.starts_with("loop{");
                if !is_loop_header || wait_indent(lines[header]) >= indent {
                    continue;
                }
                if i <= wait_block_end(&lines, header) {
                    owner = Some(header);
                    break;
                }
            }
            let Some(header) = owner else {
                continue; // not inside a loop: nothing to bound
            };
            let end = wait_block_end(&lines, header);
            let block = lines[header..=end].join("\n");
            let deadline_bounded = block.contains("Instant::now()")
                || block.contains(".elapsed()")
                || block.contains("elapsed(")
                || block.contains("deadline");
            if deadline_bounded {
                continue;
            }
            // A yield that is NOT a wait says so: an explicit F21 marker in
            // the block names why no deadline applies.
            if line.contains("F21:")
                || (i > 0 && lines[i - 1].contains("F21:"))
                || block.contains("F21:")
            {
                continue;
            }
            offenders.push(format!(
                "{}:{}: yield_now() inside a wait with no deadline — bound it by \
                 Instant::now() + Duration, or mark the site with F21: and say why \
                 it is not a wait",
                path.display(),
                i + 1
            ));
        }
    }
    assert!(
        offenders.is_empty(),
        "TRIPWIRE FIRED: a wait bounded by a retry count instead of a deadline: \
         {offenders:?}"
    );
}

/// Indentation of a line in spaces. rustfmt owns the shape of this tree, so
/// indentation is the block boundary the scanner reads.
fn wait_indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Last line of the block opened by the loop header at `header`: the first
/// following non-empty line whose indentation is back at the header's level.
fn wait_block_end(lines: &[&str], header: usize) -> usize {
    let level = wait_indent(lines[header]);
    for (i, line) in lines.iter().enumerate().skip(header + 1) {
        if line.trim().is_empty() {
            continue;
        }
        if wait_indent(line) <= level {
            return i;
        }
    }
    lines.len().saturating_sub(1)
}
/// F45: in the Miri lane a SLEEP is not a synchronization.
///
/// The lane interprets every thread on ONE host core, so a test that
/// orders two threads by a DURATION races the interpreter: the park of
/// the caller and the sleep of the main thread are two independent
/// clocks, and the loser of that race sees a state the test never asked
/// for. The CI Miri lane failed
/// `tests/backpressure.rs::adaptive_block_parks_on_friction_then_admits`
/// with "admitted after friction park: BulkheadFull" -- the library was
/// RIGHT (park, re-check, refuse), the sleep was the bug. The same shape
/// passes on a fast host and fails on a slow one: a flake that ships.
///
/// THE LAW: a test in the Miri lane that spawns threads may not use a
/// bare `thread::sleep` as its ordering primitive. It must order the
/// threads with an explicit handshake -- an atomic, a channel, or a
/// deadline-bounded poll -- or mark the sleep with `MIRI-SLEEP:` and say
/// why that sleep is a WALL-CLOCK BUDGET and not an ordering barrier.
///
/// The lane is read from the CI workflow, so a suite added to the lane is
/// covered the moment it lands there.
#[test]
fn test_the_miri_lane_never_orders_two_threads_by_a_bare_sleep() {
    let ci = std::fs::read_to_string(".github/workflows/ci.yml").expect("read ci.yml");
    let suites = miri_lane_suites(&ci);
    assert!(
        !suites.is_empty(),
        "TRIPWIRE FIRED: no Miri lane found in .github/workflows/ci.yml -- this scanner reads the lane from CI, so an empty lane means the workflow changed shape and the tripwire now guards nothing"
    );
    let mut offenders: Vec<String> = Vec::new();
    for suite in &suites {
        let path = std::path::Path::new("tests").join(format!("{suite}.rs"));
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let lines: Vec<&str> = source.lines().collect();
        for func in top_level_functions(&source) {
            // A `#[cfg_attr(miri, ignore)]` test never runs in the lane, so
            // it cannot break the lane.
            if func.miri_ignored || !func.body.iter().any(|(_, l)| l.contains("thread::spawn")) {
                continue;
            }
            for (index, line) in &func.body {
                if !line.contains("thread::sleep") {
                    continue;
                }
                // A declared exception: the sleep is a WALL-CLOCK BUDGET
                // and the order comes from somewhere else.
                if line.contains("MIRI-SLEEP:")
                    || (*index > 0 && lines[index - 1].contains("MIRI-SLEEP:"))
                {
                    continue;
                }
                // A sleep inside a POLL loop is a poll interval, not an
                // order: the loop exits on an EVENT and must be bounded by
                // a deadline (an unbounded poll is a hang, not a wait).
                let bounded = enclosing_loop(&lines, *index)
                    .map(|header| {
                        let end = wait_block_end(&lines, header);
                        let block = lines[header..=end].join("\n");
                        block.contains("Instant::now()")
                            || block.contains(".elapsed()")
                            || block.contains("deadline")
                    })
                    .unwrap_or(false);
                if !bounded {
                    offenders.push(format!("{suite}.rs:{} :: {}", index + 1, func.name));
                }
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "TRIPWIRE FIRED: a test in the Miri lane orders two threads by a bare thread::sleep -- a wall-clock GUESS, not a synchronization (F45). Use an explicit handshake (an atomic, a channel, or a deadline-bounded poll), or mark the sleep with MIRI-SLEEP: and say why it is a wall-clock budget. Offenders: {offenders:?}"
    );
}

/// The suites the CI Miri lane runs, read from the workflow itself.
///
/// Two shapes carry the lane: the explicit
/// `cargo miri test --locked --test <suite>` lines and the leak lane
/// `for suite in ...; do` list. A `$suite` variable is not a suite name.
fn miri_lane_suites(ci: &str) -> Vec<String> {
    let mut suites: Vec<String> = Vec::new();
    let mut pending = String::new();
    for line in ci.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("for suite in") {
            pending.push_str(rest);
            continue;
        }
        if !pending.is_empty() {
            pending.push(' ');
            pending.push_str(trimmed);
            if pending.contains("; do") {
                let body = pending
                    .split("; do")
                    .next()
                    .unwrap_or_default()
                    .replace("\\", " ");
                for word in body.split_whitespace() {
                    push_lane_suite(&mut suites, word);
                }
                pending.clear();
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("cargo miri test") {
            let mut words = rest.split_whitespace();
            while let Some(word) = words.next() {
                if word == "--test" {
                    if let Some(name) = words.next() {
                        push_lane_suite(&mut suites, name);
                    }
                    break;
                }
                if !word.starts_with("-") {
                    break;
                }
            }
        }
    }
    suites
}

/// Add one suite name to the lane list, once.
fn push_lane_suite(suites: &mut Vec<String>, name: &str) {
    if name.is_empty() || name.contains("$") || suites.iter().any(|s| s == name) {
        return;
    }
    suites.push(name.to_string());
}

/// The loop that owns a line: the nearest loop header above it whose
/// block still contains it.
fn enclosing_loop(lines: &[&str], index: usize) -> Option<usize> {
    let indent = wait_indent(lines[index]);
    for header in (0..index).rev() {
        let trimmed = lines[header].trim_start();
        let is_loop_header = trimmed.starts_with("for ")
            || trimmed.starts_with("while ")
            || trimmed.starts_with("loop {")
            || trimmed.starts_with("loop{");
        if !is_loop_header || wait_indent(lines[header]) >= indent {
            continue;
        }
        if index <= wait_block_end(lines, header) {
            return Some(header);
        }
    }
    None
}

/// One top-level function of a test file.
struct ScanFn<'a> {
    name: String,
    /// The body lines with their absolute line numbers.
    body: Vec<(usize, &'a str)>,
    /// The function carries `#[cfg_attr(miri, ignore)]`, so it never runs
    /// in the Miri lane.
    miri_ignored: bool,
}

/// The top-level functions of a test file.
///
/// rustfmt owns the shape of this tree: a top-level item starts at
/// column 0, so a function body ends at the next column-0 line that is
/// not a comment. A nested `fn` inside a test belongs to that test,
/// not to the lane scan.
fn top_level_functions(source: &str) -> Vec<ScanFn<'_>> {
    let lines: Vec<&str> = source.lines().collect();
    let mut out: Vec<ScanFn<'_>> = Vec::new();
    let mut index = 0usize;
    while index < lines.len() {
        let line = lines[index];
        let indent = line.len() - line.trim_start().len();
        let trimmed = line.trim_start();
        let is_fn = indent == 0
            && (trimmed.starts_with("fn ")
                || trimmed.starts_with("pub fn ")
                || trimmed.starts_with("async fn ")
                || trimmed.starts_with("pub async fn "));
        if !is_fn {
            index += 1;
            continue;
        }
        // The attributes above the function: a `#[cfg_attr(miri, ignore)]`
        // test never runs in the lane.
        let mut miri_ignored = false;
        let mut look = index;
        while look > 0 {
            let above = lines[look - 1].trim();
            if above.starts_with("#[") {
                if above.contains("miri") && above.contains("ignore") {
                    miri_ignored = true;
                }
                look -= 1;
                continue;
            }
            if above.is_empty() || above.starts_with("//") {
                look -= 1;
                continue;
            }
            break;
        }
        let signature = trimmed
            .strip_prefix("pub async fn ")
            .or_else(|| trimmed.strip_prefix("pub fn "))
            .or_else(|| trimmed.strip_prefix("async fn "))
            .or_else(|| trimmed.strip_prefix("fn "))
            .unwrap_or(trimmed);
        let name = signature
            .split("(")
            .next()
            .unwrap_or("<fn>")
            .trim()
            .to_string();
        let mut body: Vec<(usize, &str)> = Vec::new();
        let mut cursor = index + 1;
        while cursor < lines.len() {
            let inner = lines[cursor];
            let inner_indent = inner.len() - inner.trim_start().len();
            let content = inner.trim();
            if inner_indent == 0 && !content.is_empty() && !content.starts_with("//") {
                break;
            }
            body.push((cursor, inner));
            cursor += 1;
        }
        out.push(ScanFn {
            name,
            body,
            miri_ignored,
        });
        index = cursor.max(index + 1);
    }
    out
}

/// The docs must never carry a QUOTATION MARKER instead of a backtick.
///
/// A whole section of the User Guide was written with `§` where a backtick
/// belonged (`§write_token§`, `§§§rust`): on GitHub it renders as
/// noise, and a code fence that never opens swallows the rest of the
/// page. The section sign is ALSO a legal section marker in these files
/// (`§4.6c`), so the rule is precise: a section sign is legal only in front
/// of a DIGIT. A code quote is never a section number.
#[test]
fn test_the_docs_never_use_a_section_sign_as_a_backtick() {
    for doc in [
        "docs/USER_GUIDE.md",
        "docs/INVARIANTS.md",
        "CHANGELOG.md",
        "README.md",
    ] {
        let text = read_doc(doc);
        for (idx, line) in text.lines().enumerate() {
            let mut rest = line;
            while let Some(pos) = rest.find('§') {
                let after = &rest[pos + '§'.len_utf8()..];
                assert!(
                    after.starts_with(|c: char| c.is_ascii_digit()),
                    "TRIPWIRE FIRED: {doc} line {} uses a section sign where a backtick
                     belongs — the text renders as noise on GitHub. Write `code` (or a
                     fenced block), not §code§. The sign is only legal as a
                     section reference (§4.6c), so it must be followed by a digit.",
                    idx + 1
                );
                rest = &rest[pos + '§'.len_utf8()..];
            }
        }
    }
}

/// The snapshot version claims in the docs must match the code.
///
/// `SNAPSHOT_VERSION` is 8; three places in the User Guide still said "v6"
/// (the heartbeat, the execution envelope and the quick reference). A
/// version claim is a WIRE-format claim: a reader who trusts "v6" goes
/// looking for a frame that does not exist.
#[test]
fn test_the_snapshot_version_claims_match_the_code() {
    let version = snubber::SNAPSHOT_VERSION;
    let guide = read_doc("docs/USER_GUIDE.md");
    for stale in ["frame is now v6", "frame stays v6", "frame is v6"] {
        assert!(
            !guide.contains(stale),
            "TRIPWIRE FIRED: docs/USER_GUIDE.md still claims '{stale}' — the snapshot
             is v{version}. A stale version claim sends the reader after a frame
             that does not exist."
        );
    }
    assert!(
        guide.contains(&format!("Snapshot v{version}")),
        "TRIPWIRE FIRED: docs/USER_GUIDE.md does not name the snapshot version
         (v{version}) at all — the version claim must be one number, everywhere."
    );
}

/// The User Guide examples must match the API they call.
///
/// The multi-node example still used the pre-0.8 `register(name, node)` and passed
/// `Anomaly::node` by value into a `&NodeLabel` parameter, so it did not compile
/// — and the guide is not a doctest source, so nothing caught it. The
/// example is pinned against the real signatures in the source.
#[test]
fn test_the_user_guide_examples_match_the_api() {
    let guide = read_doc("docs/USER_GUIDE.md");
    let src = read_doc("src/diagnostics.rs");
    assert!(
        src.contains("pub fn diagnostic_line(node: &NodeLabel"),
        "TRIPWIRE FIRED: the diagnostic_line signature moved — re-pin the User Guide."
    );
    assert!(
        src.contains("pub fn register_as(&mut self, label: NodeLabel"),
        "TRIPWIRE FIRED: the register_as signature moved — re-pin the User Guide."
    );
    assert!(
        !guide.contains("diagnostic_line(anomaly.node"),
        "TRIPWIRE FIRED: docs/USER_GUIDE.md passes Anomaly::node by value into a
         &NodeLabel parameter — the example does not compile."
    );
    assert!(
        guide.contains("diagnostic_line(&anomaly.node"),
        "TRIPWIRE FIRED: docs/USER_GUIDE.md lost the &NodeLabel borrow in the
         diagnostic_line example."
    );
    assert!(
        !guide.contains("set.register(\""),
        "TRIPWIRE FIRED: docs/USER_GUIDE.md still calls the pre-0.8 register(name,
         node) — the example does not compile. Use register_as(label, node)."
    );
    assert!(
        guide.contains("register_as("),
        "TRIPWIRE FIRED: docs/USER_GUIDE.md lost the register_as example."
    );
}

/// The README example table must match the examples ON DISK.
///
/// A new example nobody lists is invisible; a table row that points at a
/// file that moved is a broken link. The README is the showcase of the
/// tree, so the tree and the showcase must agree -- in BOTH directions.
#[test]
fn test_the_readme_example_table_matches_the_examples_on_disk() {
    let readme = read_doc("README.md");
    let dir = std::path::Path::new("examples");

    // 1. Every example on disk is listed in the table.
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .expect("the examples directory exists")
        .filter_map(|entry| {
            let path = entry.expect("a readable directory entry").path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                return None;
            }
            path.file_name()
                .and_then(|name| name.to_str())
                .map(std::string::ToString::to_string)
        })
        .collect();
    files.sort();
    // The KILL HARNESS is a TOOL, not a showcase: the CI stress lanes and
    // the supervisor tests drive it by name, and it kills OS processes.
    let harness = "process_termination_loop.rs";
    let mut listed = 0usize;
    for file in &files {
        if file == harness {
            continue;
        }
        assert!(
            readme.contains(&format!("examples/{file}")),
            "TRIPWIRE FIRED: examples/{file} is not in the README table -- a new example nobody can find"
        );
        listed += 1;
    }
    assert!(
        listed >= 24,
        "TRIPWIRE FIRED: the README table lists {listed} examples -- the showcase shrank"
    );

    // 2. Every link the README carries points at a file that exists.
    let mut checked = 0usize;
    let mut cursor = 0usize;
    while let Some(offset) = readme[cursor..].find("examples/") {
        let start = cursor + offset + "examples/".len();
        let rest = &readme[start..];
        let end = rest.find([')', ' ', '\r', '\n']).unwrap_or(rest.len());
        let link = &rest[..end];
        cursor = start + end;
        if !link.ends_with(".rs") {
            continue;
        }
        assert!(
            dir.join(link).exists(),
            "TRIPWIRE FIRED: the README links examples/{link}, which is not on disk"
        );
        checked += 1;
    }
    assert!(
        checked >= listed,
        "TRIPWIRE FIRED: the README links {checked} examples but {listed} are on disk -- the table and the tree disagree"
    );
}

/// The verdict types must stay `#[must_use]`: a dropped verdict is a
/// SILENT bug, and the compiler is the only guard that never sleeps.
///
/// A careless caller writes `let _ = node.enter_auto(..)?;` and never
/// learns why the request was refused. The `#[must_use]` on the verdict
/// (and on the `Result` that carries it) is what turns that silence into
/// a build warning. Drop one attribute and the whole class of mistakes
/// comes back -- so the attribute is pinned here.
#[test]
fn test_the_verdict_types_stay_must_use() {
    let cases: &[(&str, &str)] = &[
        ("src/node.rs", "pub enum EnterError"),
        ("src/node.rs", "pub enum SnubberError<E>"),
        ("src/node.rs", "pub enum TimeoutCheck"),
        ("src/async_engine/gate.rs", "pub enum Refusal"),
        ("src/async_engine/lease.rs", "pub enum LeaseSend"),
        ("src/async_engine/resource.rs", "pub enum ResourceSend"),
        ("src/erased.rs", "pub struct ErasedGuard"),
    ];
    for (path, decl) in cases {
        let src = read_doc(path);
        let idx = src.find(decl).unwrap_or_else(|| {
            panic!("TRIPWIRE FIRED: {path} no longer declares {decl} -- re-pin the verdict list")
        });
        let marked = src[..idx]
            .lines()
            .rev()
            .take(12)
            .any(|line| line.trim_start().starts_with("#[must_use"));
        assert!(
            marked,
            "TRIPWIRE FIRED: {decl} lost its #[must_use] -- a dropped verdict is a silent bug"
        );
    }
}

/// The crate must never read the WALL clock.
///
/// Every deadline, lease and pulse in this crate is measured on a
/// MONOTONIC clock (`Instant`). A wall clock (`SystemTime`) can jump
/// backwards -- NTP, a manual change, a VM resume -- and a deadline that
/// jumps backwards never fires, while one that jumps forwards fires
/// early. The guide says "monotonic, never `SystemTime`"; this pins it
/// at the SOURCE level, because a single `SystemTime::now()` in a hot
/// path would be invisible in every runtime test.
#[test]
fn test_the_crate_never_reads_the_wall_clock() {
    let mut offenders: Vec<String> = Vec::new();
    for entry in std::fs::read_dir("src").expect("the src directory exists") {
        let path = entry.expect("a readable directory entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        let src = std::fs::read_to_string(&path).expect("a readable source file");
        for needle in ["SystemTime::", "UNIX_EPOCH"] {
            if src.contains(needle) {
                offenders.push(format!(
                    "{}: {needle}",
                    path.file_name().and_then(|n| n.to_str()).unwrap_or("?")
                ));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "TRIPWIRE FIRED: the crate reads the WALL clock ({}) -- a clock jump would \
         corrupt every deadline, lease and pulse. Use Instant.",
        offenders.join(", ")
    );
}

/// The guard's `#[must_use]` message must NAME the `let _ =` footgun.
///
/// The compiler cannot save the caller here: `let _ = node.enter_auto(..)`
/// binds NOTHING, so the guard is dropped at the end of the statement and
/// the rollback runs right there. The lint that sees it
/// (`let_underscore_drop`) is ALLOW-BY-DEFAULT, so the message is the
/// only thing standing between a careless reader and a transaction that
/// dies before the work starts.
#[test]
fn test_the_guard_must_use_names_the_let_underscore_footgun() {
    for (path, decl) in [
        ("src/node.rs", "pub struct TrackedGuard"),
        ("src/erased.rs", "pub struct ErasedGuard"),
    ] {
        let src = read_doc(path);
        let idx = src.find(decl).unwrap_or_else(|| {
            panic!("TRIPWIRE FIRED: {path} no longer declares {decl} -- re-pin the guard list")
        });
        let head = &src[..idx];
        let message = head
            .lines()
            .rev()
            .take(12)
            .find(|line| line.trim_start().starts_with("#[must_use"))
            .unwrap_or_else(|| {
                panic!("TRIPWIRE FIRED: {decl} lost its #[must_use] -- a dropped guard is a silent bug")
            });
        assert!(
            message.contains("let _"),
            "TRIPWIRE FIRED: the #[must_use] message of {decl} does not name the \
             `let _ =` footgun -- that is the shape the compiler cannot catch: \
             {message}"
        );
    }
}

/// The `task_ttl` SCOPE must be stated the SAME WAY in the API doc and in
/// the guide.
///
/// The builder's rustdoc used to say the opposite of the code: "a re-park
/// starts a fresh clock ... `task_ttl` bounds ONE queue wait". The code
/// stamps the origin at the FIRST park and NEVER re-stamps it (a
/// re-stamp would let a spinning executor starve the check), so the lease
/// bounds the TOTAL queue residence. The guide already said so -- the API
/// doc was the odd one out, and a reader who trusted it would expect a
/// per-wait budget and get a total one.
#[test]
fn test_the_task_ttl_scope_is_stated_the_same_way_everywhere() {
    let src = node_source();
    let start = src
        .find("/// Task TTL: maximum allowed wait duration")
        .expect("TRIPWIRE FIRED: src/node.rs lost the task_ttl doc block");
    let end = src[start..]
        .find("pub fn task_ttl(mut self")
        .map(|n| start + n)
        .expect("TRIPWIRE FIRED: src/node.rs lost `pub fn task_ttl`");
    let block = &src[start..end];

    assert!(
        !block.contains("fresh clock"),
        "TRIPWIRE FIRED: the task_ttl doc claims a FRESH clock on every re-park -- \
         the code never re-stamps the origin, so the lease bounds the TOTAL \
         queue residence. {block}"
    );
    assert!(
        block.contains("TOTAL queue residence"),
        "TRIPWIRE FIRED: the task_ttl doc must name the scope it implements -- \
         the TOTAL queue residence of one admission. {block}"
    );

    let guide = read_doc("docs/USER_GUIDE.md");
    assert!(
        guide.contains("never re-stamped") && guide.contains("total queue residence"),
        "TRIPWIRE FIRED: the guide must keep the task_ttl scope: the lease clock \
         starts at the first park, is never re-stamped, and bounds the TOTAL \
         queue residence."
    );
}

/// The threat model must NAME the limit of the keyed wire: AUTHENTICITY,
/// not FRESHNESS.
///
/// The keyed tag covers the body (task + opcode + payload) and carries no
/// nonce and no sequence, so a CAPTURED frame verifies again when it is
/// replayed. The guide's table said what the keyed wire catches and what it
/// does not -- but the replay was in neither column, so a reader concluded
/// the keyed wire closed the forgery hole completely.
#[test]
fn test_the_threat_model_names_the_replay_limit() {
    let guide = read_doc("docs/USER_GUIDE.md");
    assert!(
        guide.contains("a replay"),
        "TRIPWIRE FIRED: the guide's threat table must name the replay limit of \
         the keyed wire -- the tag carries no nonce, so a captured frame \
         verifies again."
    );
    assert!(
        guide.contains("no nonce and no sequence"),
        "TRIPWIRE FIRED: the guide's threat table must say WHY a replay verifies: \
         the tag carries no nonce and no sequence."
    );
}

/// The replay limit must be followed by the FACT the crate states: a
/// re-arm of a settled task id is COUNTED and MARKED, and the APP judges
/// it. A guide that names the limit but not the reaction leaves the reader
/// with a warning and no tool.
#[test]
fn test_the_threat_model_names_the_replay_fact() {
    let guide = read_doc("docs/USER_GUIDE.md");
    assert!(
        guide.contains("replayed_arms()") && guide.contains("RescuedToken::replayed"),
        "TRIPWIRE FIRED: the guide must name the replay FACT -- the drain counts \
         the re-arms (replayed_arms()) and marks the rescued token \
         (RescuedToken::replayed)."
    );
    assert!(
        guide.contains("ReplayPolicy::Arm") && guide.contains("ReplayPolicy::Refuse"),
        "TRIPWIRE FIRED: the guide must name BOTH replay policies -- the default \
         (Arm: keep the rescue, mark it) and the opt-in strict one (Refuse: no \
         rescue for a re-arm)."
    );
    assert!(
        guide.contains("the crate can state the fact"),
        "TRIPWIRE FIRED: the guide must say that the crate states the FACT and the \
         app judges it -- the crate does not call a re-arm an attack."
    );
}

/// The two contours must classify the QUEUE TTL expiry, and must say that
/// a REFUSAL never feeds the failure streak.
///
/// The guide's table lists the catastrophic kinds and the shedding kinds;
/// `QueueTtlExpired` was in NEITHER, while the code books it as a
/// `FaultKind::Timeout` record -- so a slow queue lands in the
/// catastrophic contour. The reader has to know two things: the expiry is
/// visible as a timeout record, and it is NOT a settled failure (no
/// streak, no breaker trip).
#[test]
fn test_the_contours_classify_the_queue_ttl_expiry() {
    let guide = read_doc("docs/USER_GUIDE.md");
    assert!(
        guide.contains("A settled failure feeds the streak"),
        "TRIPWIRE FIRED: the guide must keep the rule that a REFUSAL never feeds \
         the failure streak -- only a settled failure does."
    );
    assert!(
        guide.contains("queue TTL expiry"),
        "TRIPWIRE FIRED: the guide's contours must name the QUEUE TTL expiry -- \
         it is booked as a Timeout record, so it lands in the catastrophic \
         contour even though it never trips the breaker."
    );
}

/// A published doc that NAMES an evidence-backed oracle must also say
/// WHERE the evidence lives.
///
/// The evidence tree is local-only: it is not in the git tree and not in
/// the published crate. An oracle that reads it (the bench oracle, the
/// pool-storm oracle) therefore SKIPS loudly on a fresh checkout. A doc
/// that names such an oracle without saying so points a reader at a
/// "committed report" they cannot fetch -- and the word "committed" is
/// exactly the promise that cannot be kept.
///
/// The law: the doc names the RUN and the HARNESS, never a file no
/// reader can fetch. When it names an oracle, it names the SKIP.
#[test]
fn test_the_guide_points_at_no_unpublished_evidence() {
    let guide = read_doc("docs/USER_GUIDE.md");

    // The oracle names the guide is allowed to quote, and the paragraph
    // each one lives in must carry the local-only law.
    for oracle in [
        "test_bench_numbers_match_evidence_artifact",
        "test_pool_storm_tables_match_committed_reports",
        "test_storm_tables_match_committed_reports",
    ] {
        if !guide.contains(oracle) {
            continue;
        }
        // Take the PARAGRAPH around the mention: the law has to stand
        // next to the name, not somewhere else in the file.
        let pos = guide.find(oracle).expect("oracle present");
        let start = guide[..pos].rfind("\n\n").map(|n| n + 2).unwrap_or(0);
        let end = guide[pos..]
            .find("\n\n")
            .map(|n| pos + n)
            .unwrap_or(guide.len());
        let paragraph = &guide[start..end];

        for token in ["local to the repository owner", "skips loudly"] {
            assert!(
                paragraph.contains(token),
                "TRIPWIRE FIRED: the guide paragraph naming `{oracle}` does not \\
                 say `{token}` -- the evidence is local-only (not published), so \\
                 an oracle that reads it SKIPS on a fresh checkout. A reader who \\
                 reads the name without the skip goes looking for a committed \\
                 report that is not in the tree: {paragraph}",
            );
        }
    }

    // The stale phrasing this gate exists for: "the artifact" and the
    // "committed reports" promise. The guide has no artifact to point at.
    for stale in [
        "from the artifact",
        "committed reports",
        "committed report ",
    ] {
        assert!(
            !guide.contains(stale),
            "TRIPWIRE FIRED: docs/USER_GUIDE.md says `{stale}` -- the evidence tree \\
             is not published, so the guide must name the RUN and the HARNESS, \\
             never a file no reader can fetch",
        );
    }
}

/// A published doc must not carry a LONE carriage return (a CR that is
/// not part of a CRLF).
///
/// One stray CR makes git treat the file as binary: the EOL normalization
/// is skipped, and a 30-line edit lands in the tree as a 3600-line
/// rewrite. The symptom is invisible in the diff summary ("everything
/// changed") and expensive to undo -- the review reads as a full-file
/// replacement, and the real edit disappears in it. This gate reads the
/// BYTES, so it sees what the decoder would smooth over.
#[test]
fn test_the_published_docs_carry_no_lone_carriage_return() {
    for doc in [
        "README.md",
        "BENCHMARKS.md",
        "CHANGELOG.md",
        "docs/USER_GUIDE.md",
        "docs/INVARIANTS.md",
    ] {
        let bytes = std::fs::read(doc).unwrap_or_else(|err| panic!("cannot read {doc}: {err}"));
        let mut lone: Vec<usize> = Vec::new();
        for (i, b) in bytes.iter().enumerate() {
            if *b == b'\r' && (i + 1 >= bytes.len() || bytes[i + 1] != b'\n') {
                lone.push(i);
            }
        }
        assert!(
            lone.is_empty(),
            "TRIPWIRE FIRED: {doc} carries {} lone CR byte(s) (first at offset {}) -- a CR that is not part of a CRLF makes git treat the file as binary, so the EOL normalization is skipped and a small edit lands as a whole-file rewrite",
            lone.len(),
            lone.first().copied().unwrap_or(0)
        );
    }
}

/// The LEASE CAPACITY CONTRACT must be stated where a reader meets it:
/// the guide (section 7), the rustdoc of the binding, and the invariant
/// catalogue. A reader who hits the refusal has to find the NUMBER that
/// closes it -- and the code has to name the same relation.
#[test]
fn test_the_lease_capacity_contract_is_stated_where_it_is_read() {
    let guide = std::fs::read_to_string("docs/USER_GUIDE.md")
        .expect("Failed to read docs/USER_GUIDE.md for the lease capacity contract");
    let at = guide
        .find("### 7. Bounded Reaper Channel")
        .expect("section 7 missing from docs/USER_GUIDE.md");
    let window = &guide[at..guide.len().min(at + 8000)];
    assert!(
        window.contains("max_in_flight"),
        "TRIPWIRE FIRED: section 7 lost the relation between the mailbox capacity and \
         the bulkhead ceiling -- the builder refuses a mailbox that is too small, and \
         the reader must find the number that closes it."
    );
    assert!(
        window.contains("EvictOldest"),
        "TRIPWIRE FIRED: section 7 lost the EvictOldest extra slot: the overbooking \
         policy needs one more slot than RejectNew."
    );

    let source = node_source();
    let rustdoc = source
        .find("THE CAPACITY CONTRACT")
        .expect("the lease_sink rustdoc lost its capacity contract");
    let window = &source[rustdoc..source.len().min(rustdoc + 2000)];
    assert!(
        window.contains("max_in_flight"),
        "TRIPWIRE FIRED: the lease_sink rustdoc lost the required capacity."
    );

    let invariants = std::fs::read_to_string("docs/INVARIANTS.md")
        .expect("Failed to read docs/INVARIANTS.md for the lease capacity contract");
    assert!(
        invariants.contains("### Invariant 42:"),
        "TRIPWIRE FIRED: the invariant catalogue lost the lease capacity invariant."
    );
}

/// The replay detector is a NEIGHBOURHOOD check over the last
/// `SETTLED_RING_MAX` (64) settlements of ONE drain -- NOT a
/// lineage-lifetime guarantee. The published prose must not promise what
/// the ring cannot deliver.
#[test]
fn test_the_replay_detector_is_published_as_a_window_not_a_lifetime() {
    for doc in [
        "README.md",
        "CHANGELOG.md",
        "docs/USER_GUIDE.md",
        "docs/INVARIANTS.md",
        "src/drain.rs",
        "src/supervisor.rs",
        "src/pool/lane.rs",
    ] {
        let text =
            std::fs::read_to_string(doc).unwrap_or_else(|err| panic!("cannot read {doc}: {err}"));
        assert!(
            !text.contains("used once per lineage"),
            "TRIPWIRE FIRED: {doc} promises \"your task ids are used once per lineage\" -- \
             the ring is a WINDOW over the last SETTLED_RING_MAX (64) settlements of ONE \
             drain, so a captured frame replayed after 65 newer settlements is NOT \
             detected at all: no count, no mark, the arm arms normally."
        );
    }
    let guide = std::fs::read_to_string("docs/USER_GUIDE.md").expect("guide");
    assert!(
        guide.contains("SETTLED_RING_MAX"),
        "TRIPWIRE FIRED: the guide must NAME the window the detector can see."
    );
}

/// The tokens of a prose paragraph, with the punctuation that would glue a
/// number to its unit removed. The tables quote their figures as `~92 ns`
/// and `**92 ns**`; the prose quotes them BARE, and the two forms have to
/// be read by the same oracle.
fn prose_tokens(text: &str) -> Vec<String> {
    let cleaned: String = text
        .chars()
        .map(|c| match c {
            '*' | '|' | '`' | '(' | ')' | ',' | ';' | ':' => ' ',
            other => other,
        })
        .collect();
    cleaned.split_whitespace().map(str::to_string).collect()
}

/// True when the token is a latency unit.
fn is_latency_unit(token: &str) -> bool {
    matches!(token, "ns" | "\u{00b5}s" | "us")
}

/// The latency figures a text quotes: every number that sits directly in
/// front of a unit, plus every number of a slash list ("304.2 / 295.3 ns").
fn ns_figures(text: &str) -> Vec<f64> {
    let tokens = prose_tokens(text);
    let mut out = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let Ok(value) = token.parse::<f64>() else {
            continue;
        };
        let next = tokens.get(index + 1).map(String::as_str).unwrap_or("");
        if is_latency_unit(next) || next == "/" {
            out.push(value);
        }
    }
    out
}

/// The (p99 against median) pairs a text quotes.
fn ns_pairs(text: &str) -> Vec<(f64, f64)> {
    let tokens = prose_tokens(text);
    let mut out = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token != "against" || index < 2 {
            continue;
        }
        let Some(left) = tokens[index - 2].parse::<f64>().ok() else {
            continue;
        };
        let Some(right) = tokens.get(index + 1).and_then(|t| t.parse::<f64>().ok()) else {
            continue;
        };
        out.push((left, right));
    }
    out
}

/// The percentages a text quotes.
fn percent_figures(text: &str) -> Vec<f64> {
    let tokens = prose_tokens(text);
    let mut out = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token != "%" {
            continue;
        }
        if let Some(value) = index
            .checked_sub(1)
            .and_then(|j| tokens[j].parse::<f64>().ok())
        {
            out.push(value);
        }
    }
    out
}

/// The prose under a table must tell the SAME story as the table.
///
/// Measured 2026-12-09: the spread table in BENCHMARKS.md carried the fresh
/// run (p99 102.0 ns for the fast path, 185.0 ns for the contended row)
/// while the paragraph right below it still quoted an OLDER run (99.7 ns
/// against 91.7 ns, 309.0 ns against 192.9 ns). Every `~<number>` in the
/// TABLE is pinned to the artifact by
/// `test_the_spread_rows_quote_their_own_measurement`; the PROSE carried no
/// `~`, so no oracle could see it. The prose gets its own oracle now: a
/// figure it quotes must be a figure of the artifact spread table, and a
/// (p99 against median) pair must be the p99 and the median of ONE row,
/// with the percentage the prose claims.
#[test]
fn test_the_spread_prose_quotes_the_spread_table() {
    if evidence_absent(BENCH_ARTIFACT) {
        return;
    }
    let artifact_text = read_doc(BENCH_ARTIFACT);
    let bench_doc = read_doc("BENCHMARKS.md");

    const HEADER: &str = "| Operation | Median | p90 | p99 | Worst batch | Notes |";
    let Some(start) = artifact_text.find(HEADER) else {
        panic!("TRIPWIRE FIRED: the bench artifact carries no spread table");
    };
    let after_header = start + HEADER.len();
    let tail = match artifact_text[after_header..].find('\n') {
        Some(offset) => &artifact_text[after_header + offset + 1..],
        None => "",
    };
    let mut rows: Vec<Vec<f64>> = Vec::new();
    for line in tail.lines() {
        if line.starts_with("|---") {
            continue;
        }
        if !line.starts_with("| `") {
            break;
        }
        let values: Vec<f64> = artifact_measurements(line)
            .into_iter()
            .map(|(value, _, _)| value)
            .collect();
        rows.push(values);
    }
    assert!(
        rows.len() >= 40,
        "the spread table carried only {} rows -- the table shape broke and a green result here means nothing",
        rows.len()
    );

    // The prose block that sits DIRECTLY under the spread table.
    let Some(doc_start) = bench_doc.find("## Spread of each run") else {
        panic!("TRIPWIRE FIRED: BENCHMARKS.md has no Spread section");
    };
    let mut prose = String::new();
    let mut seen_table = false;
    for line in bench_doc[doc_start..].lines().skip(1) {
        if line.starts_with('|') {
            seen_table = true;
            continue;
        }
        if !seen_table {
            continue;
        }
        if line.trim().is_empty() {
            if prose.is_empty() {
                continue;
            }
            break;
        }
        if line.starts_with('#') {
            break;
        }
        prose.push_str(line);
        prose.push(' ');
    }
    assert!(
        !prose.is_empty(),
        "TRIPWIRE FIRED: BENCHMARKS.md carries no prose under the spread table"
    );

    // (1) every figure the prose quotes is a figure of the spread table.
    for figure in ns_figures(&prose) {
        assert!(
            rows.iter()
                .any(|row| row.iter().any(|value| (value - figure).abs() < 1e-9)),
            "TRIPWIRE FIRED: the prose under THE SPREAD quotes {figure} ns, a figure of NO row of the spread table in {BENCH_ARTIFACT} -- the paragraph and the table above it tell two stories about the same run"
        );
    }

    // (2) every (p99 against median) pair is the p99 and the median of ONE
    // row, and the percentage the prose claims is the one they give.
    let pairs = ns_pairs(&prose);
    assert!(
        pairs.len() >= 2,
        "TRIPWIRE FIRED: the prose under THE SPREAD quotes no (p99 against median) pair -- the oracle would go vacuously green"
    );
    let percentages = percent_figures(&prose);
    for (p99, median) in pairs {
        assert!(
            rows.iter().any(|row| {
                row.len() >= 4
                    && (row[0] - median).abs() < 1e-9
                    && ((row[2] - p99).abs() < 1e-9 || (row[3] - p99).abs() < 1e-9)
            }),
            "TRIPWIRE FIRED: the prose under THE SPREAD quotes the pair ({p99} ns against {median} ns), which is not the p99 and the median of ONE row in {BENCH_ARTIFACT}"
        );
        let expected = (p99 - median) / median * 100.0;
        assert!(
            percentages.iter().any(|p| (p - expected).abs() <= 0.05),
            "TRIPWIRE FIRED: the prose under THE SPREAD claims no percentage for the pair ({p99} ns against {median} ns) -- that pair is {expected:.1} % above its median"
        );
    }
}

/// Every latency figure quoted in the CONTENDED and COMPARISON prose must be
/// a figure of a RECORDED run.
///
/// The table cells are pinned to their own artifacts by the row-pairing
/// oracles; the PROSE was not, and it drifted: the contended paragraph
/// quoted 195.6 ns and the comparison paragraph quoted 177 ns -- figures of
/// NO run in the evidence tree -- while the table right above them said
/// 160.6 ns. A reader saw four numbers for one entity. The rule now: a
/// bare figure in those sections is a figure of SOME artifact under
/// docs/evidence, so a figure that no run ever produced cannot be
/// published. The FAULT STORM section joined the list when the storm rows
/// were published -- it quotes bare figures the same way.
#[test]
fn test_the_contended_prose_figures_come_from_a_recorded_run() {
    let dir = std::path::Path::new("docs/evidence");
    let Ok(entries) = std::fs::read_dir(dir) else {
        eprintln!(
            "SKIP: docs/evidence/ is not published (the evidence is local-only) -- this oracle had nothing to check on this tree"
        );
        return;
    };
    let mut recorded: Vec<f64> = Vec::new();
    let mut files = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        files += 1;
        recorded.extend(ns_figures(&text));
    }
    assert!(
        files >= 5,
        "the evidence tree carried only {files} markdown artifacts -- the scan is broken"
    );
    assert!(
        recorded.len() >= 200,
        "only {} figures were read from the evidence tree -- the scan is broken",
        recorded.len()
    );

    let bench_doc = read_doc("BENCHMARKS.md");
    let mut checked = 0usize;
    for heading in [
        "## Contended Multi-Threaded Latencies",
        "## Fault storm",
        "## Compared with other libraries",
    ] {
        let Some(start) = bench_doc.find(heading) else {
            panic!("TRIPWIRE FIRED: BENCHMARKS.md has no {heading} section");
        };
        let section: String = bench_doc[start..]
            .lines()
            .skip(1)
            .take_while(|line| !line.starts_with("## "))
            .collect::<Vec<_>>()
            .join("\n");
        for line in section.lines().filter(|line| !line.starts_with('|')) {
            for figure in ns_figures(line) {
                assert!(
                    recorded
                        .iter()
                        .any(|value| (value - figure).abs() < 1e-9),
                    "TRIPWIRE FIRED: {heading} quotes {figure} ns and no run under docs/evidence ever measured it -- a figure of no run is a CLAIM, not a measurement. Quote the number the artifact records."
                );
                checked += 1;
            }
        }
    }
    assert!(
        checked >= 10,
        "only {checked} prose figures were checked -- the section scan broke"
    );
}

/// The published docs must not name a STALE snapshot frame version.
///
/// A wire-version claim is a WIRE-FORMAT claim: a reader who trusts "v5"
/// goes looking for a frame that does not exist. The guide scanner covered
/// the guide; the stale tail lived elsewhere -- the API row of
/// BENCHMARKS.md still said "pulse fields since v3; frame is v5" while the
/// frame is v8. CHANGELOG.md is exempt: it IS the history.
#[test]
fn test_the_published_docs_carry_no_stale_snapshot_version() {
    for doc in [
        "BENCHMARKS.md",
        "README.md",
        "docs/USER_GUIDE.md",
        "docs/INVARIANTS.md",
    ] {
        let text = read_doc(doc);
        for stale in [
            "frame is v5",
            "frame is v6",
            "frame is v7",
            "pulse fields since v3",
            "since v3",
        ] {
            assert!(
                !text.contains(stale),
                "TRIPWIRE FIRED: {doc} still claims {stale} -- the snapshot frame is v{} and a stale version claim sends the reader after a frame that does not exist",
                snubber::SNAPSHOT_VERSION
            );
        }
    }
}

/// A planned abort still OWES its compensation.
///
/// "Planned" names the FAULT KIND, not the compensation: an abort books no
/// fault kind, but the transaction still needs undoing, so the notice flies
/// and the reaper MUST undo up to the stage. Only `commit()` and
/// `scoped_async` on `Err` leave the reaper with nothing to do -- there
/// the compensation ALREADY RAN. A newcomer who read "planned abort" next
/// to "books no fault kind" used to conclude that a clean abort needs no
/// reaper work; the guide must say the opposite in as many words.
#[test]
fn test_a_planned_abort_still_owes_its_compensation() {
    let guide = read_doc("docs/USER_GUIDE.md");
    let row = guide
        .lines()
        .find(|line| line.starts_with("| `abort(reason)`"))
        .expect("TRIPWIRE FIRED: the LeaseEvent table must name abort(reason)");
    assert!(
        row.contains("undo up to `stage`"),
        "TRIPWIRE FIRED: the abort(reason) row must tell the reaper what to do -- a planned abort still owes a compensation: {row}"
    );
    assert!(
        !row.contains("nothing to compensate"),
        "TRIPWIRE FIRED: the abort(reason) row says there is nothing to compensate -- only commit() and scoped_async on Err leave the reaper idle: {row}"
    );
    assert!(
        guide.contains("the compensation is still owed"),
        "TRIPWIRE FIRED: the guide must say, in words, that a planned abort still owes its compensation -- planned names the FAULT KIND, not the work"
    );
    let scoped = guide
        .lines()
        .find(|line| line.starts_with("| a planned abort"))
        .expect("TRIPWIRE FIRED: the scoped_async table must name the planned abort");
    assert!(
        scoped.contains("still flies"),
        "TRIPWIRE FIRED: the planned abort row of the scoped_async table must say that the notice STILL FLIES: {scoped}"
    );
}
/// The bench tables carry row counts, and the prose states them. The count
/// drifted twice (74 -> 82 -> 86) while the prose kept claiming that BOTH
/// tables held the same number of rows -- they never did: the spread table
/// publishes a SUBSET, the rows whose tail matters.
///
/// This oracle counts both tables and reads the two numbers out of the
/// prose. A row added to either table without the prose following is RED
/// here; a prose number nobody counts is RED too.
#[test]
fn test_the_bench_row_counts_match_the_prose() {
    let doc = read_doc("BENCHMARKS.md");

    fn table_rows(doc: &str, heading: &str) -> Vec<String> {
        let start = doc
            .find(heading)
            .unwrap_or_else(|| panic!("BENCHMARKS.md has no {heading} section"));
        let mut rows = Vec::new();
        let mut in_table = false;
        for line in doc[start + heading.len()..].lines() {
            if line.starts_with('|') {
                if !in_table {
                    in_table = true;
                    continue;
                }
                if line.starts_with("|---") {
                    continue;
                }
                rows.push(line.to_string());
            } else if in_table {
                break;
            }
        }
        rows
    }

    let matrix = table_rows(&doc, "## Full operation matrix");
    let spread = table_rows(&doc, "## Spread of each run");
    assert!(
        matrix.len() >= 40,
        "the matrix table carried only {} rows -- the table shape broke and a green result here means nothing",
        matrix.len()
    );
    assert!(
        spread.len() >= 10,
        "the spread table carried only {} rows -- the table shape broke and a green result here means nothing",
        spread.len()
    );

    let claimed = |anchor: &str| -> usize {
        let at = doc
            .find(anchor)
            .unwrap_or_else(|| panic!("BENCHMARKS.md lost the sentence {anchor}"));
        let tail = &doc[at + anchor.len()..];
        let end = tail
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(tail.len());
        tail[..end]
            .parse()
            .unwrap_or_else(|_| panic!("BENCHMARKS.md states no row count after {anchor}"))
    };

    let matrix_claim = claimed("The matrix holds ");
    let spread_claim = claimed("spread table further down holds ");
    assert_eq!(
        matrix_claim,
        matrix.len(),
        "TRIPWIRE FIRED: BENCHMARKS.md says the matrix holds {matrix_claim} rows; it holds {}",
        matrix.len()
    );
    assert_eq!(
        spread_claim,
        spread.len(),
        "TRIPWIRE FIRED: BENCHMARKS.md says the spread table holds {spread_claim} rows; it holds {}",
        spread.len()
    );
}

/// PROVENANCE.md publishes how many entries the exporters' label map
/// carries. The map grew (52 -> 64 -> 81 -> 83) and the prose kept the
/// old number, so the two maps are read here: they must agree with EACH
/// OTHER, key for key, and with the number PROVENANCE publishes.
#[test]
fn test_the_exporter_label_maps_match_the_provenance_count() {
    let sh = exporter_labels(&read_doc("scripts/bench.sh"), "labels = {", ":");
    let ps = exporter_labels(&read_doc("scripts/bench.ps1"), "$labels = @{", "=");
    assert!(
        sh.len() >= 40,
        "the .sh label map carried only {} entries -- the parser broke and a green result here means nothing",
        sh.len()
    );
    assert_eq!(
        sh.len(),
        ps.len(),
        "TRIPWIRE FIRED: the two exporters carry label maps of different sizes ({} and {}) -- one platform would publish a row the other cannot name",
        sh.len(),
        ps.len()
    );
    let sh_keys: Vec<&str> = sh.iter().map(|(key, _)| key.as_str()).collect();
    let ps_keys: Vec<&str> = ps.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(
        sh_keys, ps_keys,
        "TRIPWIRE FIRED: the two exporters carry DIFFERENT label maps -- one row would print under two names"
    );

    let provenance = read_doc("PROVENANCE.md");
    let at = provenance
        .find("-entry label map")
        .unwrap_or_else(|| panic!("PROVENANCE.md lost the label-map sentence"));
    let head = &provenance[..at];
    let digits: String = head
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let claimed: usize = digits
        .chars()
        .rev()
        .collect::<String>()
        .parse()
        .unwrap_or_else(|_| panic!("PROVENANCE.md states no label-map count"));
    assert_eq!(
        claimed,
        sh.len(),
        "TRIPWIRE FIRED: PROVENANCE.md says the exporters carry {claimed} labels; the map holds {}",
        sh.len()
    );
}

/// The rule is "README.md and docs/USER_GUIDE.md quote no numbers" -- and
/// the oracle beside it could only see a TILDE latency (~92 ns). A
/// measured PERCENTAGE (the CRC32 seal is ~97 % of the encode cost), a
/// cost spelled out in words (single-digit nanoseconds, two nanoseconds per
/// byte) and a BARE latency (5 µs) all walked through it: the guide
/// published measured figures while the bench file said it quoted none.
///
/// A structural ZERO (0 ns (generics)) is allowed: it claims no
/// measurement, and the quick reference needs it. A bare PERCENTAGE (0%
/// CPU, a 70 % ambush gate) is allowed too: the tilde marks a measurement,
/// a bare number is a policy constant.
#[test]
fn test_readme_and_guide_quote_no_measured_figure() {
    for doc in ["README.md", "docs/USER_GUIDE.md"] {
        let text = read_doc(doc);
        assert!(
            !text.to_lowercase().contains("nanosecond"),
            "TRIPWIRE FIRED: {doc} spells a time figure out in words -- measured figures live in BENCHMARKS.md; link to it instead"
        );
        for (index, _) in text.match_indices('~') {
            let tail = &text[index + 1..];
            let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() {
                continue;
            }
            let rest = tail[digits.len()..].trim_start();
            if rest.starts_with('%') {
                panic!(
                    "TRIPWIRE FIRED: {doc} quotes the measured percentage ~{digits} % -- measured figures live in BENCHMARKS.md; link to it instead"
                );
            }
        }
        let chars: Vec<char> = text.chars().collect();
        for index in 0..chars.len() {
            if !chars[index].is_ascii_digit() {
                continue;
            }
            let mut end = index;
            while end < chars.len() && chars[end].is_ascii_digit() {
                end += 1;
            }
            let number: String = chars[index..end].iter().collect();
            let mut probe = end;
            while probe < chars.len() && chars[probe] == ' ' {
                probe += 1;
            }
            let unit: String = chars[probe..(probe + 2).min(chars.len())].iter().collect();
            if !matches!(unit.as_str(), "ns" | "us" | "\u{b5}s") {
                continue;
            }
            if matches!(chars.get(probe + 2), Some(c) if c.is_alphanumeric()) {
                continue;
            }
            assert!(
                number.trim_start_matches('0').is_empty(),
                "TRIPWIRE FIRED: {doc} quotes the latency {number} {unit} -- measured figures live in BENCHMARKS.md; link to it instead"
            );
        }
    }
}

/// The prose ABOVE the spread table told its own story: it said "the
/// difference between 96 ns and 96 ns" -- two identical numbers, in a
/// sentence no oracle could see, because the spread oracle read only the
/// prose UNDER the table. The intro gets the same rule now: every latency
/// figure it quotes must be a figure of the spread table.
#[test]
fn test_the_spread_intro_quotes_the_spread_table() {
    if evidence_absent(BENCH_ARTIFACT) {
        return;
    }
    let artifact_text = read_doc(BENCH_ARTIFACT);
    let doc = read_doc("BENCHMARKS.md");

    const HEADER: &str = "| Operation | Median | p90 | p99 | Worst batch | Notes |";
    let Some(start) = artifact_text.find(HEADER) else {
        panic!("TRIPWIRE FIRED: the bench artifact carries no spread table");
    };
    let after_header = start + HEADER.len();
    let tail = match artifact_text[after_header..].find('\n') {
        Some(offset) => &artifact_text[after_header + offset + 1..],
        None => "",
    };
    let mut rows: Vec<Vec<f64>> = Vec::new();
    for line in tail.lines() {
        if line.starts_with("|---") {
            continue;
        }
        if !line.starts_with("| ") {
            break;
        }
        rows.push(
            artifact_measurements(line)
                .into_iter()
                .map(|(value, _, _)| value)
                .collect(),
        );
    }
    assert!(
        rows.len() >= 40,
        "the artifact spread table carried only {} rows -- the table shape broke and a green result here means nothing",
        rows.len()
    );

    let section = doc
        .find("## Spread of each run")
        .expect("TRIPWIRE FIRED: BENCHMARKS.md has no Spread section");
    let section = &doc[section..];
    let table_at = section
        .find("\n| ")
        .expect("TRIPWIRE FIRED: the Spread section carries no table");
    let intro = &section[..table_at];
    let figures = ns_figures(intro);
    assert!(
        !figures.is_empty(),
        "TRIPWIRE FIRED: the intro above the spread table quotes no latency figure -- this oracle would go vacuously green"
    );
    for figure in figures {
        assert!(
            rows.iter()
                .any(|row| row.iter().any(|value| (value - figure).abs() < 1e-9)),
            "TRIPWIRE FIRED: the intro above the spread table quotes {figure} ns, a figure of NO row of the spread table in {BENCH_ARTIFACT} -- the paragraph and the table below it tell two stories about the same run"
        );
    }
}

/// The bare-metal promise is a PLATFORM BOUNDARY: the crate needs a
/// 32-bit CAS (the pulse's fetch_add and the ISR latch's fetch_or/swap),
/// so a bare Cortex-M0 (thumbv6m) does not build at all -- not even the
/// bridge alone. The README used to promise "core-only bare metal" with
/// no CAS named, and the guide named only the ISR bridge. Both must keep
/// the boundary.
#[test]
fn test_the_bare_metal_cas_boundary_is_stated() {
    let readme = read_doc("README.md");
    let guide = read_doc("docs/USER_GUIDE.md");
    for (name, text) in [("README.md", &readme), ("docs/USER_GUIDE.md", &guide)] {
        assert!(
            text.contains("thumbv6m"),
            "TRIPWIRE FIRED: {name} must NAME the target that cannot build the crate -- a bare Cortex-M0 has no CAS, so the crate does not build there"
        );
        assert!(
            text.contains("portable-atomic"),
            "TRIPWIRE FIRED: {name} must name the shim that makes that target build"
        );
    }
    assert!(
        readme.contains("compare-and-swap"),
        "TRIPWIRE FIRED: the README must name the REQUIREMENT (32-bit compare-and-swap), not only the target"
    );
    assert!(
        guide.contains("32-bit CAS"),
        "TRIPWIRE FIRED: the guide must say the WHOLE crate needs the CAS, not only the ISR bridge"
    );
}

/// The armed table's ceiling is a BOUND with a consequence: the 65th
/// concurrent un-settled transaction on one pipe is refused, counted, and
/// LOSES its rescue. Both the guide and the invariants must say so -- a
/// reader who knows only "the table holds 64" cannot see the transaction
/// that never gets rescued.
#[test]
fn test_the_armed_ceiling_states_its_consequence() {
    for (name, text) in [
        ("docs/USER_GUIDE.md", &read_doc("docs/USER_GUIDE.md")),
        ("docs/INVARIANTS.md", &read_doc("docs/INVARIANTS.md")),
    ] {
        assert!(
            text.contains("ARMED_SLOTS_MAX"),
            "TRIPWIRE FIRED: {name} must name the armed table's ceiling"
        );
        assert!(
            text.contains("arm_overflow()"),
            "TRIPWIRE FIRED: {name} must name the counter that reports a refused arm"
        );
        assert!(
            text.to_lowercase().contains("loses its rescue"),
            "TRIPWIRE FIRED: {name} must state the CONSEQUENCE of the ceiling: a refused arm loses that transaction's rescue"
        );
    }
}
