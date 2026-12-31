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
2. **Indexed file backend** (`smooth_platform::files::indexed`, gated by
   `search.nexindex`, default off): walks the home folder in the
   background (skips program folders), answers word searches from
   memory. Windows Search and Everything stay the fallbacks when it is
   off or has nothing. Nex's Tantivy/MFT stack is not ported in this
   slice — walk first, measure, then decide.
3. **Ranking**: Nex frecency (launch count/recency) beyond Smooth habits.
4. **Dropped**: Nex result rows/actions are *not* ported. Smooth's
   result actions (pin, run as admin, reveal, uninstall) are better
   integrated here; keep them.

## Limits of the merge

- Nex's GPUI windows and three-process split do not move; Smooth is
  single-process DComp. Nex pieces arrive as logic/providers inside
  Smooth's architecture, not as the Nex UI.
- Nex helper/elevation machinery stays Nex-side unless a Smooth surface
  needs it (Alt+Tab over elevated windows already exists upstream).
