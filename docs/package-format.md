# Runway package format, version 2

This document describes what `runway package` produces and what client libraries read. Rationale lives in the design notes.

## Overview

A package is a **directory tree**. It is shipped either:

- **exploded:** as a plain directory, e.g. committed to git and embedded with Go's `//go:embed all:migrations`; or
- **zipped:** as a zip archive of exactly the same tree.

Clients should load both through one filesystem abstraction (Go: `fs.FS`; `zip.Reader` implements it).

A package contains **one project** (one package name), compiled per engine. Packages that depend on each other are **separate packages**, never bundled together. A client is given a list of packages.

Clients never parse SQL, never compute dependency graphs between changes, and never compute hashes. Everything they need is precomputed here.

## Layout

```
package.json
engines/
  postgres/
    metadata.json
    changes/
      create_users@1/
        change.json
        deploy.json
        revert.json          (optional)
        verify.json          (optional)
      countries@1/
        change.json
        deploy.json
        data/
          countries.csv      (data files referenced by copy steps)
      create_users@2/        (revision 2 of create_users)
        ...
    plans/
      v1.0/
        plan.json
  sqlite/
    ...
```

- Engine directory names are the engine identifiers: `postgres`, `sqlite`, `mysql`, `mssql`. These are the same strings used in `package.json`. (Format v1 used `pg` for the directory; v2 does not.)
- Every change directory is named `<name>@<revision>`, **including revision 1**, so a path can always be built from a sequence entry without special cases.
- Plans live under `plans/<name>/`, separately from changes, so neither needs a `@` prefix.
- All paths inside the package use `/` and are case-sensitive.
- All JSON files are UTF-8. Packages are **byte-for-byte reproducible**: object keys are in a fixed order, files are sorted, and the zip carries no meaningful timestamps. Clients don't need to care, but must not assume anything else.

## `package.json`

```json
{
  "format": 2,
  "name": "auth",
  "release": true,
  "engines": ["postgres", "sqlite"],
  "dependencies": [
    {
      "name": "core",
      "requires": [
        { "type": "plan", "name": "v1.2" },
        { "type": "change", "name": "add_mfa" }
      ]
    }
  ],
  "vars": [
    { "name": "app_role", "default": null },
    { "name": "schema", "default": "app" }
  ],
  "runway_version": "0.2.0"
}
```

| Field | Meaning |
|---|---|
| `format` | Package format version. This document is `2`. Clients **must refuse** any format they don't know. |
| `name` | The package name (from `name` in the project's `runway.toml`). Unique per database. |
| `release` | `true` if built with `runway package --release`: everything is in locked plans, and all dependencies were release packages too. `false` for development builds. See the client guide for how to treat dev packages. |
| `engines` | Engines this package was compiled for. Each has a directory under `engines/`. |
| `dependencies` | Other packages this one depends on, and the specific items it requires from each. A change requirement has no revision: any applied revision of that change meets it. The client checks that each required item exists in the supplied dependency package (for the engine in use). The dependency's version is chosen by the language's package manager; Runway only checks that what's required is present. |
| `vars` | Run-time variables used by this package's steps, sorted by name, each with a `default` (a string, or `null` for none). See "Variables". |
| `runway_version` | Version of the packager. Informational; `runway package --check` ignores it when the checking version is semver-compatible. |

## `engines/<engine>/metadata.json`

The execution order for this package on this engine.

```json
{
  "sequence": [
    { "type": "change", "name": "create_users", "revision": 1, "released": true },
    { "type": "change", "name": "create_posts", "revision": 1, "released": true },
    { "type": "plan",   "name": "v1.0",                       "released": true },
    { "type": "change", "name": "create_users", "revision": 2, "released": false }
  ],
  "verify_after": [
    { "name": "create_users", "revision": 2 }
  ]
}
```

| Field | Meaning |
|---|---|
| `sequence` | Every change and plan marker, in the order they must be applied. A change can appear several times with different revisions. |
| `type` | `"change"` or `"plan"`. |
| `revision` | Changes only. Starts at 1. |
| `released` | `true` if the entry is part of a locked plan. Released entries are frozen. The client uses this flag only to word errors ("released change modified" vs "unreleased change modified, run `runway rebase`"). |
| `verify_after` | The changes whose verify steps are re-run after every successful migration: the end points among unreleased changes, plus the targets of the latest plan, leaving out revisions superseded by a later revision of the same change. Entries name the change (`create_users`), never its frozen directory (`create_users@1`). Precomputed by the packager. May be empty. Every entry must be a change in the sequence; clients refuse the package otherwise. |

Plan markers have no scripts. They are recorded in history when reached.

## `engines/<engine>/changes/<name>@<revision>/change.json`

```json
{
  "name": "create_users",
  "revision": 2,
  "hash": "9c1e…",
  "revert_hash": "41ab…",
  "requires": [{ "name": "create_users", "revision": 1 }, { "name": "roles", "revision": 1 }]
}
```

| Field | Meaning |
|---|---|
| `hash` | Opaque string. Clients compare it for **equality only**, against the hash recorded in history. It covers exactly what this engine runs for this change. |
| `revert_hash` | Opaque string, or `null` if there is no revert script. Clients record it in history. Only the Runway CLI uses it (to find the old revert script during `runway rebase`). |
| `requires` | The changes in this package that come right before this one: its `requires`, with a required plan replaced by the changes it contains, plus the revision this one replaces. Requirements on other packages aren't listed. Baselining uses it to find end points. Every entry must be a change in the sequence; clients refuse the package otherwise. Absent in packages built by runway 0.1.x; treat absent as unknown, not as empty. |

## `engines/<engine>/plans/<name>/plan.json`

```json
{
  "name": "v1.0",
  "parent": "v0.9",
  "hash": "77d0…"
}
```

`parent` may be `null`. `hash` is opaque and is recorded in history when the plan marker is applied.

## Script files: `deploy.json`, `revert.json`, `verify.json`

`deploy.json` is required for every change. `revert.json` and `verify.json` are optional; a missing file means "no script".

```json
{
  "steps": [
    { "sql": "BEGIN", "source": { "file": "changes/countries/deploy.sql", "line": 1 } },
    { "sql": "CREATE TABLE countries (code text PRIMARY KEY, name text)", "source": { "file": "changes/countries/deploy.sql", "line": 2 } },
    { "copy": {
        "table": "countries",
        "columns": ["code", "name"],
        "file": "data/countries.csv",
        "format": "csv",
        "header": true,
        "delimiter": ",",
        "quote": "\"",
        "null": ""
      },
      "source": { "file": "changes/countries/deploy.sql", "line": 3 } },
    { "sql": "COMMIT", "source": { "file": "changes/countries/deploy.sql", "line": 4 } }
  ]
}
```

Each step has **exactly one** of `sql` or `copy`, plus `source`.

### `sql` steps

`sql` is either a **string**, or an **array of parts** when the statement uses run-time variables:

```json
{ "sql": ["GRANT SELECT ON audit TO ", { "var": "app_role", "quote": "identifier" }, ";"] }
```

Each part is a string (used as-is) or `{ "var": <name>, "quote": "identifier" | "literal" }`. Concatenate the parts, replacing each variable with its quoted value (see "Variables"), to get the statement.

- One statement (or, on MSSQL, one `GO`-separated batch), without a trailing `;`. Execute it as-is.
- Transaction control (`BEGIN`, `COMMIT`, `ROLLBACK`, `START TRANSACTION`, …) appears as ordinary `sql` steps. **Scripts own their transactions**; clients never add their own around script steps.
- The text is exactly as written by the author (includes and variables already resolved by the packager). Clients must not rewrite it.

### Variables

Scripts reference run-time variables psql-style: `:"name"` as an identifier and `:'name'` as a string literal. The value is chosen per database when migrating: clients take values as an option (the CLI as `--set name=value`), falling back to the `default` in `package.json`. A variable with neither is an error before anything runs (`MissingVariable` in the client guide).

Quoting, per engine:

| | `identifier` | `literal` |
|---|---|---|
| Postgres, SQLite | `"…"`, with `"` doubled | `'…'`, with `'` doubled |
| MySQL | `` `…` ``, with `` ` `` doubled | `'…'`, with `'` and `\` doubled |
| MSSQL | `[…]`, with `]` doubled | `'…'`, with `'` doubled |

Hashes cover the variable's name and quoting, never its value, so a change has the same hash on every database.

Values set with `\set` inside a script, and unquoted `:name` references, are resolved when packaging and never appear as parts.

### `copy` steps

Bulk-load rows from a data file in the change directory into a table.

| Field | Meaning |
|---|---|
| `table` | Target table, as written by the author (may be schema-qualified or quoted, e.g. `auth.users` or `"Users"`). Insert it verbatim into SQL. |
| `columns` | Target columns, as written, in file order. Insert verbatim. |
| `file` | Path relative to the change directory. |
| `format` | Always `"csv"` in format 2. |
| `header` | If `true`, the first record is a header and is skipped. |
| `delimiter`, `quote` | Single characters. Defaults `,` and `"`. |
| `null` | The unquoted field value that means SQL `NULL`. Default: empty string. A quoted empty string (`""`) is an empty string, not `NULL`. |

Files are UTF-8, RFC 4180 CSV (quoted fields may contain delimiters, doubled quotes and newlines). Values are passed to the database **as text**, and the database casts them to the column types.

How to load is engine-specific; see the client guide. A copy step runs inside whatever transaction the script opened.

### `source`

`{ "file": "changes/create_users/deploy.sql", "line": 12 }`: where the step came from, as a path relative to the project root (included files show their own path), for error messages. Informational only.

## Differences from format 1

- `package.json` gains `format`, `name`, `release`, `dependencies`, `vars`, `runway_version`.
- `sql` may be an array of parts with run-time variables.
- Engine directories use `postgres`, not `pg`.
- Sequence entries are objects, not strings; plan markers are no longer `@`-prefixed strings.
- Changes live under `changes/<name>@<revision>/`, plans under `plans/<name>/`.
- Scripts are compiled step lists (`*.json`), not raw `.sql` files.
- `verify_after` and `released` are new.

There is **no compatibility requirement with format 1**: it was never released. Runway 0.1.0, the first release, already writes format 2.
