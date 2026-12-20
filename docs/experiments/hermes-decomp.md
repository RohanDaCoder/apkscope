# Hermes (React Native) decompilation: wrapping hermes-decomp, measured

Experiment branch only — no PR. Per CONTRIBUTING.md ("no new dependencies without
asking in the issue first") and the project's from-scratch identity, the direction is
the maintainer's call; the numbers below are filed upstream as an issue. Everything
was measured on this branch, based on `main` @ 40b82b3 (v0.14.0).

## What a React Native app ships

A React Native app built with the Hermes engine compiles its JavaScript to Hermes
bytecode, usually `assets/index.android.bundle` (magic `C6 1F BC 03 C1 03 19 1F`).
The DEX holds only the RN runtime; the endpoints, keys and app logic live in the
bundle — which is why `search` already reads its string table (`src/assets.rs`, PR
#69). apkscope's own "Honest limits" note: Hermes bytecode itself is not
disassembled, and the reader has not been checked on a real React Native app.

The upstream format is stable and documented (HBC versions 40–99; the 128-byte
header layout the string-table reader relies on is the same across the versions
React Native ships).

## What this branch adds

`apkscope hermes app.apk [--bundle NAME] [--function N]`:

- finds every Hermes bundle in `assets/` and `res/raw/` (the same detection as the
  search scopes) and prints its header facts: version, function count, string count;
- decompiles to JavaScript. Two cfg variants of the same command:
  - `hermes` feature on: the `hbc-decomp` library v0.2.4 (git, tag `v0.2.4`) runs
    in process, on a 256 MiB stack (`run_big_stack`) with rayon workers configured
    for 64 MiB stacks, as its docs require for deep recursion;
  - feature off (the default build): the command extracts the bundle to a temp file
    and runs the external `hermes-decomp` binary (`HERMES_DECOMP` or `PATH`);
    without one it prints the header facts and points at its releases.

CLI only: MCP and viewer wiring belong to a real PR, per the all-three-surfaces rule.

## The numbers

All release builds, `cargo build --release --no-default-features` (the repo's
release profile: `lto = true`, `codegen-units = 1`, `strip = true`), glibc x86_64:

| build | binary | delta |
| --- | --- | --- |
| `main` @ 40b82b3 | 8,502,360 B | — |
| + `hermes`, external binary does the decompiling | 8,530,264 B | **+27,904 B (+0.3%)** |
| + `hermes`, hbc-decomp v0.2.4 compiled in | 13,712,728 B | **+5,209,368 B (+61.3%)** |

Reference points:

- the standalone `hermes-decomp` v0.2.4 linux-x86_64 release binary is
  **17,813,912 B** — roughly the size of apkscope itself; the external variant
  trades binary size for that second executable;
- the in-process variant adds **9 packages** to `Cargo.lock` (`hbc-decomp`,
  `rayon`, `rayon-core`, `crossbeam-deque`, `crossbeam-epoch`, `rmp`, `rmp-serde`,
  `colored`, `either`); `regex`, `serde`, `serde_json`, `sha1` and `sha2` were
  already in the tree. The standalone hermes-decomp workspace is a much larger tree
  (348 packages in its own lock), but most of that is its CLI and MCP crates, which
  a library consumer does not take;
- hbc-decomp is **not published on crates.io** (docs.rs has no `hbc-decomp`), so the
  dependency is a git reference pinned to tag `v0.2.4` — there is no registry
  version to audit against. MIT licensed, Apache-2.0 compatible.

Correctness on the corpus: both variants decompile the test bundle to
**byte-identical** JavaScript (`diff` clean), including `--function N`.

## How it was measured

- Test bundle: `sample.js` from hermes-decomp's `examples/react-native` corpus,
  compiled with the real toolchain — `hermesc` from facebook/hermes v0.13.0 —
  producing HBC v96, 12 functions, 41 strings, 2,602 B. Packaged as
  `assets/index.android.bundle` in a minimal APK.
- The header facts are asserted against that real bundle in
  `tests/apkscope/commands_hermes.rs` (149 tests pass, `cargo clippy -D warnings`
  and `cargo fmt --check` clean in both feature variants).
- Reproduce: `cargo build --release --no-default-features`, then
  `apkscope hermes app.apk` with and without `HERMES_DECOMP` set; compare with
  `--features hermes --no-default-features`.
- Not measured here: timing on a large real RN app (the bench harness needs a PR
  number; the real PR would run `cargo bench --no-default-features -- --pr <N>`),
  and real-app quality checks, which the contribution rules require for a merge.

## The trade-offs

**Wrap as a crate (feature on).** Best UX: one executable, offline, MCP can call
it, no second tool to install. Costs: +61% binary size on the CLI build (the
musl release is 8.6 MB today), 9 new crates, and a git dependency with no registry
audit trail — exactly the three things the project trades on.

**Wrap as a binary (feature off).** The apkscope binary stays as it is, and the
decompiler improves upstream without a rebuild. Costs: a second 17.8 MB download
that is not "one executable" anymore, a subprocess boundary for MCP, and a tool
outside the project's control in the path of every `hermes` call.

**Extend our own reader.** `src/assets.rs` already parses the header and the
string table in the default build; the function-header table sits right after it
(16 bytes per function), then opcodes, then xrefs, then decompilation — staged
the way il2cpp was (366 lines for metadata and method lookup). No dependencies,
no size story, keeps the from-scratch identity; but it is weeks of work to reach
what hermes-decomp does today, and HBC version quirks (40–99) have to be learned
one by one — hermes-decomp's own corpus (compiled per hermesc version, validated
round-trip) shows how much checking that path needs.

## Open questions

- Which direction: crate, external binary, or the staged own reader?
- If any wrap lands: is a git dependency acceptable while hbc-decomp stays
  unpublished on crates.io?
- Should the header facts (version, function count, string count) land as a small
  standalone improvement regardless — they cost ~28 KB and read every RN bundle
  that exists today?
