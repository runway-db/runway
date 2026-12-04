# Conformance cases

The shared test suite for Runway client libraries. Every client runs these cases and must produce the same results, history rows included. The Rust client runs them in `tests/conformance.rs`, on SQLite always and on Postgres when `DATABASE_URL` is set. Other clients (e.g. runway-go) run the same files.

Each `cases/<case>/` holds a `case.json` (runs and expected outcomes) and the packages it uses, under `packages/<dir>/`. Runs refer to packages by `<dir>`, so a case can hold several versions of one package (`core`, `core-next`, `core-modified`). Every case runs against each engine it lists, on a fresh database.

## Adding a case

Write the source projects under `cases/<case>/src/<dir>/`, then build each into `packages/<dir>/`:

```sh
runway package -p conformance/cases/my_case/src/core --exploded -o conformance/cases/my_case/packages/core
# add --release when every change is in a locked plan
cargo test --features full --test conformance   # SQLite; set DATABASE_URL for Postgres too
```

The fastest start is usually copying a source project from an existing case into `src/`. A project is an ordinary Runway project (`runway.toml`, `changes/<name>/{change.toml,deploy.sql,revert.sql,verify.sql}`, `plans/<name>/plan.toml`). Keep these in mind:

- **Sequence order** comes from `requires`. Changes ready at the same time sort by name, with plans first. Add `requires` if you need a specific order.
- **Released entries need a locked plan:** run `runway lock <plan> -p cases/my_case/src/<dir>` before building, and commit the `plan.lock`. A package whose changes are all in locked plans is built with `--release` automatically; anything else is a development build.
- **Several versions of a package** (e.g. `core` and `core-next`) are separate source directories with the same `name` in `runway.toml`. Identical changes get identical hashes; an edited one gets a new hash.
- **Dependencies:** `core = { path = "../core" }` in `[dependencies]` points at a sibling source directory. With a path, the CLI checks requirements at package time. To test what the client does with an unmet requirement, leave the path out (`core = {}`).
- **Variables:** use `:"name"` (identifier) or `:'name'` (literal) in SQL. Declare defaults under `[vars]` in `runway.toml`; a variable with no default needs a value in the run's `options.vars`.

`packages/` built from `src/` is generated: don't edit it by hand. The `packages_match_their_sources` test fails if a package doesn't match its source. Clients only read `packages/` and never need the CLI.

**Hand-written cases:** cases without `src/` have hand-written `packages/`, because they use features the CLI can't build yet: `copy_csv` (copy steps from `\copy`) and `revisions` (a change reworked to revision 2). Replace them with built ones once the CLI supports these.

## `case.json`

Unknown fields are errors, so a typo can't skip an assertion.

```jsonc
{
  "engines": ["postgres", "sqlite"],     // engines this case runs on
  "runs": [                               // in order, on one database
    { "op": "sql", "sql": ["CREATE TABLE users (id INTEGER)"] },   // raw setup statements

    {
      "op": "apply",                      // apply | revert | baseline | sql
      "packages": ["core", "app"],        // directories under packages/, in any order
      "target": { "package": "core", "entry": { "type": "plan", "name": "v1.0" } },
                                          // optional for apply, required for baseline;
                                          // for revert it's just an entry: { "type": "change", "name": "x", "revision": 1 }
      "options": {                        // all optional
        "dev_package_policy": "refuse",   // warn | refuse | allow
        "verify_failure_policy": "error", // warn | error
        "vars": { "app_role": "billing" },
        "baseline_verify": false
      },
      "expect": {
        "result": "ok",                   // or: "error": "HashMismatch" (names from the client guide)
        "history": [                      // optional: every _runway_history row, in id order
          { "package": "core", "name": "create_users", "revision": 1, "type": "change", "status": "success" },
          { "package": "core", "name": "v1.0", "revision": 0, "type": "plan", "status": "success",
            "reverted": true, "baseline": true }   // reverted/baseline default to false
        ],
        "checks": [                       // optional: queries returning one text value
          { "sql": "SELECT CAST(count(*) AS TEXT) FROM users", "want": "0" }
        ],
        "warnings": 1,                    // optional: number of warnings (ok results only)
        "verify_failures": 1              // optional: tolerated re-verify failures (ok results only)
      }
    },

    { "op": "revert", "packages": ["core"], "package": "core", "expect": { "result": "ok" } }
  ]
}
```

`status` is one of `pending`, `running`, `success`, `failed`. Plans have `"revision": 0`. Write `checks` queries that work on every engine the case lists, casting numbers to `TEXT`.
