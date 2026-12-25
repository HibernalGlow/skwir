# Ptilo dictionary dependency

Read-only source snapshot of HibernalGlow/Ptilo, `rust/crates/ptilo-dictionary`.
The import includes the shared fuzzy matcher from the Venire integration workspace.
Keep all business changes in Ptilo. Refresh the whole `src` directory together
with its tests from that crate. Preserve Ptilo’s GPL-3.0-or-later license here
because the enclosing workspace uses a different default. Package version and
dependency pins follow this workspace. Check the import with
`cargo test --locked -p ptilo-dictionary` and compare the source directories.
