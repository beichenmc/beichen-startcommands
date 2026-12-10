# Changelog

## 0.1.3 - 2026-12-10
- Shrink release WASM binary (`opt-level = "z"`, full LTO, `strip = true`) and guest stack size while keeping lock-free join command dispatch.

## 0.1.2 - 2026-12-10
- Release `RUNTIME` mutex before host calls in `PlayerJoin` (`run_command_as_console`, `perform_command`, `storage`, `player::has_permission`, `scheduler`) to prevent re-entrancy deadlocks.
- Make `d=`/`delay=`, `perm=`, and `w=`/`world=` join/start command flags case-insensitive.
- Add `{UUID}` / `%uuid%` placeholder substitution alongside `{PLAYER}` / `%player%`.
- Add unit tests for case-insensitive flags, invalid delays, empty entries, and placeholder rendering.
