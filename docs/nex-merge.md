# Nex launcher merge (branch `nex-launcher`)

Goal: Smooth fork where Nex's launcher strengths live inside Smooth's
shell, keeping Smooth's bar/painter/input exactly as upstream. Smooth is
GPL-3.0-only; Nex code ported here keeps its MIT notice (see file headers)
and ships under GPL-3.0 as part of the combined work. Upstream `main` is
not touched; work happens on this branch.

## Slices

1. **Query DSL** (`crates/core/src/nexsearch.rs`, wired in shell
   `search.rs`/`jobs.rs`/`app.rs`): `@apps/@files/@folders/@all/@commands`,
   `mode:`, `ext:`/`extension:`, `NOT`/`-term`, `OR` groups, `>` command
   mode, quoted phrases. `modified:`/`created:` parse but do not filter
   yet (Smooth file hits carry no dates).
2. **Indexed file backend**: Nex indexes configured roots itself
   (Tantivy + NTFS MFT discovery) instead of relying on Windows Search /
   Everything. Next slice: platform file provider behind
   `smooth_platform::files`, fed by a Nex-style indexer.
3. **Ranking**: Nex frecency/usage signals beyond Smooth habits.
4. **Launcher results surface**: Nex result rows/actions (open path,
   copy path, run admin, uninstall) mapped onto Smooth `Hit`/`Act`.

## Limits of the merge

- Nex's GPUI windows and three-process split do not move; Smooth is
  single-process DComp. Nex pieces arrive as logic/providers inside
  Smooth's architecture, not as the Nex UI.
- Nex helper/elevation machinery stays Nex-side unless a Smooth surface
  needs it (Alt+Tab over elevated windows already exists upstream).
