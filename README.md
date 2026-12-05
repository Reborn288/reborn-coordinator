# Reborn coordinator

Self-hosted coordinator for [Reborn](https://github.com/Reborn288/reborn)
workers: job queue and leases, catalog, NZB storage, replica verification,
public catalog lists and the embedded admin panel (`apps/admin`). It never
transfers content itself. Linux only (x86_64 and aarch64).

- Deployment: [docs/deployment.md](docs/deployment.md)
- Security notes: [docs/security.md](docs/security.md)

## Layout

| Path | What |
|---|---|
| `crates/coordinator` | The `reborn-coordinator` binary and library |
| `crates/release` | Builds the signed `latest.json` of a release |
| `apps/admin` | Admin panel (React), embedded at compile time |
| `packages/ui` | UI components (copy of the tool's `packages/ui`) |
| `deploy/` | Dockerfile and Compose files |

## Shared crates

The worker protocol and the shared libraries (`reborn-protocol`,
`reborn-core`, `reborn-nzb`, `reborn-updater`, …) live in the Reborn tool
repository and are pinned to one of its release tags in `Cargo.toml`.
`tests/worker_e2e.rs` runs the worker from that same tag against this
coordinator, so a tag bump is tested end to end.

To follow a new tool release:

```sh
sed -i '' 's/tag = "v0.1.19"/tag = "v0.1.20"/' Cargo.toml   # every line at once
cargo update -p reborn-protocol                              # refreshes the git sources
cargo test --workspace
```

While changing a shared crate and the coordinator together, point Cargo at a
local checkout without committing it (`.cargo/config.toml` is git-ignored):

```toml
# .cargo/config.toml
[patch."https://github.com/Reborn288/reborn"]
reborn-protocol = { path = "../reborn/crates/protocol" }
```

## Development

```sh
pnpm install && pnpm build:admin      # panel, embedded into the binary
cargo run -p reborn-coordinator       # needs REBORN_ADMIN_PASSWORD (≥ 12 chars)
pnpm --filter @reborn/admin dev       # panel with hot reload, proxies /api to :8080
```

Checks: `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo test --workspace`, `cargo deny check`, `pnpm -r typecheck`.

## Releases

Push a tag `vX.Y.Z` that matches the crate version. `.github/workflows/release.yml`
builds both Linux binaries, signs `latest.json` (secrets `REBORN_UPDATE_PUBKEY`
and `REBORN_SIGNING_KEY`, the same key pair as the tool) and publishes the
GitHub Release that running coordinators update from.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
