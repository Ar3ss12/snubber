# scripts/ -- the gates, the harnesses and the exporters

Every script here is a GATE or a HARNESS: it decides whether the crate may
ship, or it produces a measurement. Nothing here is part of the published
package (`Cargo.toml` excludes `scripts/`), and nothing here is a library
API -- the crate itself has no runtime dependency on any of it.

## The two-flavor law

The release path exists in TWO flavors and they must never drift:

| Concern | POSIX | Windows |
|---|---|---|
| Release battery | `release.sh` | `release.ps1` |
| Release identity (version vs tag vs CHANGELOG) | `check_release_tag.sh` | `check_release_tag.ps1` |
| Suite health (count + no vanity claim) | `check_test_count.sh` | `check_test_count.ps1` |
| Compile-gate verdict | `release_gate_verdict.sh` | `release_gate_verdict.ps1` |
| Bench ceiling | `bench_gate.sh` | `bench_gate.ps1` |
| Architectural gates | `check_compile_gates.sh` | `check_compile_gates.ps1` |
| API diff (semver) | `check_api_diff.sh` | `check_api_diff.ps1` |
| Bench exporter | `bench.sh` | `bench.ps1` |
| Storm harness | `stress_harness.sh` | `stress_harness.ps1` |
| Storm harness (multi-lineage) | `stress_multi_lineage.py` | `stress_multi_lineage.ps1` |

Each pair publishes a machine-checkable fingerprint, and CI compares them:

- the compile gates print `PARITY: gates=7 counters=31 functions=3 metaphors=5`
- the release battery prints `PARITY: steps=fmt,clippy,doc,suite,count,gates,lanes,identity,dryrun lanes=3`

`tests/doc_sync.rs::test_the_release_path_has_two_flavors_that_agree` compares
the SOURCES (so the drift is caught before a release, not after one), and the
CI job `Release Path Flavor Parity (.sh vs .ps1)` compares the printed lines.

**Why two flavors at all:** the Windows host that cuts the releases has no
WSL, so a POSIX-only release path is a release path that cannot be run where
the release actually happens. Hand-porting the battery found two real defects
the POSIX flavor never had -- a UTF-16 log from a PowerShell redirect, and a
case-insensitive `FAIL` scan that read the semver summary as a gate failure.

## Release path

```bash
bash scripts/release.sh                    # full sequence
bash scripts/release.sh --fast             # fmt, clippy, doc, suite + count, gates
bash scripts/release.sh --skip-publish     # + lanes + identity (no dry-run)
bash scripts/release.sh --parity           # fingerprint only (the CI parity lane)
```

```powershell
powershell -File scripts/release.ps1                 # full sequence
powershell -File scripts/release.ps1 -Mode fast      # steps 1-5
powershell -File scripts/release.ps1 -Mode nopublish
powershell -File scripts/release.ps1 -Mode parity
```

The `--skip-publish` mode is the post-publish re-verifier: a dry run fails
once the version is on crates.io.

## Gates

| Script | What it decides |
|---|---|
| `check_compile_gates.{sh,ps1}` | The 7 architectural gates: no `unsafe`, no wrapping arithmetic, no allocation under the node mutex, no forbidden metaphors, the `no_std` layer builds, the public API honors semver, no `mem::forget` leak. |
| `check_api_diff.{sh,ps1}` | `cargo-semver-checks` against the last release tag. SKIP when the tool is absent; on CI a SKIP is a FAIL. |
| `check_release_tag.{sh,ps1}` | The version in `Cargo.toml` matches the latest tag and is documented in `CHANGELOG.md`. Tags are never created here. |
| `check_test_count.{sh,ps1}` | The suite that ran is green and its counted tests (`cargo test -- --list`) clear the floor; README publishes no test count. |
| `release_gate_verdict.{sh,ps1}` | Whether a compile-gate log allows the release to continue. A real `FAIL` stops it; only the local `cargo-semver-checks` SKIP is tolerated. |
| `bench_gate.{sh,ps1}` | No key operation regressed by ~10x against a coarse ceiling. A missing `estimates.json` is a FAIL, not a SKIP. |
| `check_python_bindings.py` | The Python harnesses read no name they never bind (AST scan). |

## Harnesses and exporters

| Script | What it produces |
|---|---|
| `stress_harness.{sh,ps1}` | The single-lineage out-of-process kill storm (raw `TerminateProcess` on Windows, `SIGKILL` on POSIX). |
| `stress_multi_lineage.{ps1,py}` | N independent lineages in parallel, each with its own worker, pid file, pipe and killer. |
| `bench.{sh,ps1}` | The Criterion snapshot table (`target/bench/snapshot.md`). Both exporters publish the SAME labels. |
| `ci_storm_summary.py` | The storm's gate table as workflow annotations (the only channel an anonymous request can reach). |

## Laws

- **`.ps1` files are pure ASCII.** The CI runner decodes a BOM-less UTF-8
  file as cp1252, where an em dash's third byte becomes a closing quote
  character and the file fails to parse. Write `--`, not an em dash;
  `tests/doc_sync.rs::test_powershell_scripts_are_pure_ascii` reads the raw
  bytes and names the first offending offset.
- **`.sh` files are LF.** `.gitattributes` pins them; CRLF makes bash run
  `env bash\r` and every line dies with `\r: command not found`.
- **A green `0 passed` on an ignored lane is a FAIL.** The release lanes
  require executed tests (> 0), so a renamed test or a `cfg` slip cannot
  pass as a lane that never ran.
- **A missing measurement is a FAIL, not a SKIP.** An unexecuted bench proves
  nothing.
- **The `.ps1` and `.sh` floors are the same number.** Two floors are two
  truths, and the weaker one wins silently.
