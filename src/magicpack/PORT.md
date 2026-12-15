# magicpack in the Railway CLI

This module is a port of Railway's project-discovery engine ("magicpack"),
which also runs in Railway's own services. It is kept as close to the source
as possible so it can be re-synced. The local engine
(`src/commands/stack_engine/detect.rs`) is its only user.

## Source

- Path: `src/magicpack/` of the source, moved here with the same names and
  layout. This `PORT.md` is the only new file. The source's railpack parity
  suite (golden comparisons against `railpack prepare`) is not part of this
  port; the module's own unit tests are.

## Edits to moved code

1. `serde_yml::` -> `serde_yaml::` (9 places: `signal.rs`,
   `signals/monorepo.rs`, `signals/docker_compose.rs`). The CLI already
   depends on `serde_yaml` 0.9, which `serde_yml` was forked from. Cargo
   rejects a renamed second dependency on the same package, so the code had
   to change.
2. Three clippy allows on the single items they apply to, so the code stays
   as ported: `never_loop` on `signals/package/node.rs` `angular_output_dir`
   (deny-by-default; the loop returns from the first project by design),
   `redundant_closure` on `signals/package/rust_lang.rs`
   `deploy_requested_version`, `needless_late_init` on `deploy/java.rs`
   `profile`.

## Wiring outside the moved code (`src/main.rs`)

- `mod magicpack;` is `cfg(not(windows))` (its only user is not built on
  Windows) and carries `#[allow(clippy::collapsible_if)]`: the ported code
  nests `if`s clippy would collapse in about 110 places across 17 files.
- Dead code: the module's own `mod.rs` already has
  `#![allow(dead_code, unused_imports)]`, scoped to the module. No crate-wide
  allow was added.

## Dependencies added (`Cargo.toml`)

| Crate | Version | Why |
|---|---|---|
| `aho-corasick` | `1` | multi-pattern scans in `health_check`, `library_calls`, `structured_config` (already in the lockfile at 1.1.3, via `regex`) |
| `dotenvy` | `0.15` | `.env` parsing in `signals/dotenv.rs` (new to the lockfile) |
| `phf` | `0.11`, `macros` | static sets and maps in `discovery.rs`, `signals/framework.rs`, `signals/package/mod.rs`. Source uses 0.13; the CLI lockfile already had 0.11.3 and the macro API is the same |
| `rayon` | `1` | parallel file scans in `health_check` and `library_calls` (new: `rayon`, `rayon-core`) |
| `tracing` | `0.1` | three `warn!` calls in `signal.rs` and `heroku.rs` (already in the lockfile at 0.1.41). The CLI installs no subscriber, so they print nothing |

Already in the CLI and used as they are: `ignore`, `regex`, `serde`,
`serde_json`, `serde_yaml`, `thiserror`, `toml`.

## Known difference from the source build

The source enables `serde_json`'s `preserve_order` feature; the CLI does
not, and enabling it would change the CLI's own JSON output. In this port,
JSON object iteration is therefore alphabetical rather than in file order.
Two sites take the first object entry:
`signals/package/node.rs` `angular_output_dir` and `parse_angular_output_dir`
(an `angular.json` with several projects and no `defaultProject`). The other
iterations are order-insensitive (`any`, or collecting names). The unit
tests pass under this build.

## Running the tests

```sh
cargo test --bin railway magicpack::
```

## Re-syncing

From the CLI repository root, with `$SRC` pointing at the source:

```sh
rsync -a --delete --exclude PORT.md "$SRC/src/magicpack/" src/magicpack/
grep -rl --include='*.rs' 'serde_yml::' src/magicpack | xargs sed -i '' 's/serde_yml::/serde_yaml::/g'
```

(`sed -i ''` is the macOS form; on GNU use `sed -i`.) Then put back the three
item-level clippy allows above, check for new `crate::` paths outside
`crate::magicpack`, new external crates and new clippy findings, and update
this file.
