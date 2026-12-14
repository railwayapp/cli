# magicpack in the Railway CLI

This module is a port of Railway's project-discovery engine ("magicpack"),
which also runs in Railway's own services. It is kept as close to the source
as possible so it can be re-synced. The local engine
(`src/commands/sandbox_daemon/detect.rs`) is its only user.

## Source

- Paths: `src/magicpack/` and `tests/railpack_parity/` of the source

## Files moved

- `src/magicpack/` -> `src/magicpack/` (this directory): 42 `.rs` files,
  20,003 lines, same names and layout. This `PORT.md` is the only new file.
- `tests/railpack_parity/` -> `tests/railpack_parity/`: 181 files (6 `.rs`
  files, 936 lines; `RAILPACK_VERSION`, `fixtures.txt`,
  `execution-skips.txt`, `extra-fixtures/`, and `goldens/` with 167 files).

Nothing else was moved: the module had no `crate::` references outside
`crate::magicpack`.

## Edits to moved code

1. `serde_yml::` -> `serde_yaml::` (9 places: `signal.rs`,
   `signals/monorepo.rs`, `signals/docker_compose.rs`). The CLI already
   depends on `serde_yaml` 0.9, which `serde_yml` was forked from. Cargo
   rejects a renamed second dependency on the same package, so the code had
   to change.
2. `tests/railpack_parity/main.rs` renamed to `mod.rs`. The CLI has no
   library target, so the suite cannot be an integration test that imports
   the crate. It is compiled as a `#[cfg(test)]` module of the binary
   instead. A `main.rs` under `tests/<dir>/` would be auto-discovered as an
   integration test target and fail to build.
3. In the parity harness, `use crate::surface::` -> `use super::surface::`
   (`extract_magicpack.rs`, `extract_railpack.rs`, `report.rs`), and
   the source crate's `magicpack::` path -> `use crate::magicpack::`
   (`extract_magicpack.rs`). Both follow from edit 2.

No other byte of moved code differs from the source commit.

## Wiring outside the moved code (`src/main.rs`)

- `mod magicpack;` carries
  `#[allow(clippy::never_loop, clippy::collapsible_if, clippy::needless_late_init, clippy::redundant_closure)]`.
  Those lints fire on the upstream code as moved (8 sites; `never_loop` is
  deny-by-default and fails `cargo clippy`). They are allowed at the module
  declaration rather than fixed, so the files stay identical to the source.
- Dead code: the module's own `mod.rs` already has
  `#![allow(dead_code, unused_imports)]`, scoped to the module. No crate-wide
  allow was added.
- `#[cfg(test)] #[path = "../tests/railpack_parity/mod.rs"] mod railpack_parity;`

## Dependencies added (`Cargo.toml`)

| Crate | Version | Why |
|---|---|---|
| `aho-corasick` | `1` | multi-pattern scans in `health_check`, `library_calls`, `structured_config` (already in the lockfile at 1.1.3, via `regex`) |
| `dotenvy` | `0.15` | `.env` parsing in `signals/dotenv.rs` (new to the lockfile) |
| `phf` | `0.11`, `macros` | static sets and maps in `discovery.rs`, `signals/framework.rs`, `signals/package/mod.rs`. Source uses 0.13; the CLI lockfile already had 0.11.3 and the macro API is the same |
| `rayon` | `1` | parallel file scans in `health_check` and `library_calls` (new: `rayon`, `rayon-core`) |
| `tracing` | `0.1` | three `warn!` calls in `signal.rs` and `heroku.rs` (already in the lockfile at 0.1.41). The CLI installs no subscriber, so they print nothing |

Already in the CLI and used as they are: `ignore`, `regex`, `serde`,
`serde_json`, `serde_yaml`, `thiserror`, `toml`; for tests, `similar` (a
regular dependency here).

## Known difference from the source build

The source enables `serde_json`'s `preserve_order` feature; the CLI does
not, and enabling it would change the CLI's own JSON output. In this port,
JSON object iteration is therefore alphabetical rather than in file order.
Two sites take the first object entry:
`signals/package/node.rs` `angular_output_dir` and `parse_angular_output_dir`
(an `angular.json` with several projects and no `defaultProject`). The other
iterations are order-insensitive (`any`, or collecting names). Unit tests and
the parity suite pass under this build.

## Running the tests

```sh
cargo test --bin railway magicpack::                                   # unit tests
MAGICPACK_PARITY_STRICT=1 cargo test --bin railway railpack_parity -- --nocapture
```

The parity suite needs the fixture sources from a railpack checkout at the
tag in `tests/railpack_parity/RAILPACK_VERSION`: `RAILPACK_DIR`, or else
`~/.cache/magicpack/railpack-<tag>` (a clone of
github.com/railwayapp/railpack at that tag). Without one it prints `SKIPPED`
and passes, unless `MAGICPACK_PARITY_STRICT=1` is set. Regenerating goldens
needs Go and the network; it is done in the source and the goldens are
re-synced.

## Re-syncing

From the CLI repository root, with `$SRC` pointing at the source:

```sh
rsync -a --delete --exclude PORT.md "$SRC/src/magicpack/" src/magicpack/
rsync -a --delete "$SRC/tests/railpack_parity/" tests/railpack_parity/
mv tests/railpack_parity/main.rs tests/railpack_parity/mod.rs
grep -rl --include='*.rs' 'serde_yml::' src/magicpack | xargs sed -i '' 's/serde_yml::/serde_yaml::/g'
sed -i '' 's/^use crate::surface::/use super::surface::/' tests/railpack_parity/*.rs
sed -i '' 's/^use [a-z_]*::magicpack::/use crate::magicpack::/' tests/railpack_parity/extract_magicpack.rs
```

(`sed -i ''` is the macOS form; on GNU use `sed -i`.) Then check for new
`crate::` paths outside `crate::magicpack`, new external crates, and new
clippy findings, and update this file with the new source commit.
