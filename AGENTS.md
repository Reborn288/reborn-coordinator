# Guía para agentes y colaboradores automáticos

- **Layout**: workspace Rust en `crates/*` (`coordinator`, `release`); panel en
  `apps/admin` y `packages/ui` (pnpm). Solo Linux.
- **Crates compartidos**: vienen de `Reborn288/reborn` por git, fijados a una
  etiqueta en `Cargo.toml`. No se editan aquí; se cambian en ese repositorio,
  se etiqueta allí y se sube la etiqueta aquí (ver README).
- **Comprobar siempre**: `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace`, `cargo deny check`, `pnpm -r typecheck`.
- **Toolchain**: usa rustup (`~/.cargo/bin` delante en PATH); la versión se fija en
  `rust-toolchain.toml`.
- **Nunca**: credenciales reales, publicaciones reales en Usenet, despliegues,
  pushes o releases sin autorización expresa del usuario.
- **Secretos**: tipo `reborn_core::Secret`; redacta texto libre con `reborn_core::redact`.
- **Red**: URLs de terceros siempre con `reborn_providers::net_guard` (SSRF).
- **Base de datos en producción**: copias con `VACUUM INTO`, nunca `.backup` sobre
  la base viva.
- **No borrar trabajo ya hecho**: un cambio no elimina, oculta ni desactiva funciones,
  textos, ajustes, endpoints o pruebas existentes (de cualquier autor) salvo que la tarea
  lo pida explícitamente y sea necesario; en ese caso se dice en el commit/PR qué se quita
  y por qué. Antes de abrir un PR, revisa `git diff main...HEAD` buscando líneas borradas.
  Si cambias un comportamiento visible del panel, compruébalo en la UI y añade o ajusta un test.
