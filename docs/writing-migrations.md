# Writing migrations

Runway orders changes by their `requires`, not by when they were written. Two
changes with no path between them can run in either order: on a fresh database
in graph order, and on a long-lived development database in whatever order it
pulled them. This page covers how to write changes so that the order doesn't
matter, and how Runway checks that it doesn't.

## A change

```
changes/add_users/
  change.toml     requires, description, per-engine settings
  deploy.sql      applies the change
  revert.sql      undoes it (optional, but needed for `down` and `rebase`)
  verify.sql      checks the schema it created (optional, recommended)
```

`runway add change add_users` creates all of this. Its `requires` holds the
graph's current end points, which are the changes and plans nothing depends on yet. That
way a new change comes after everything that exists when you write it. Remove a requirement
only if you're sure the change is independent of it.

Engine-specific scripts (`deploy.postgres.sql`) take precedence over the shared
ones (`deploy.sql`). `[engine.mysql] enabled = false` leaves a change out for
one engine.

## Scripts own their transactions

Runway never wraps a script in a transaction. Each script opens and commits its
own, so it behaves the same everywhere and can also be run by hand (`psql -f`):

```sql
BEGIN;
CREATE TABLE users (id bigint PRIMARY KEY, email text NOT NULL);
CREATE UNIQUE INDEX users_email ON users (email);
COMMIT;
```

A script that ends inside a transaction fails, and the transaction is rolled back.

- Postgres and SQLite: `BEGIN; … COMMIT;`.
- SQL Server: `BEGIN TRANSACTION; … COMMIT;`, with `GO` separating batches.
- MySQL commits implicitly around DDL, so there's nothing to wrap. Keep MySQL
  changes small. A failure part-way through leaves the change half applied, and you clean it up
  by hand, then run `runway resolve`.
- Statements that refuse to run in a transaction (`CREATE INDEX CONCURRENTLY`,
  `ALTER TYPE … ADD VALUE` on older Postgres) go in a script of their own,
  without `BEGIN`.

## Variables

Values that differ per environment come from variables, written psql-style:

```sql
GRANT SELECT ON users TO :"app_role";      -- quoted as an identifier
COMMENT ON TABLE users IS :'description';  -- quoted as a string literal
```

Values come from `--set app_role=web`, a `RUNWAY_SET_app_role=web` environment
variable (`--set` wins), or `Options::vars`. Defaults go under
`[vars]` in `runway.toml`. Run-time values never affect a change's hash. A
`\set name value` line in a script, and an unquoted `:name`, are filled in at
packaging time instead.

## Loading data

Seed and reference data goes in CSV files next to the change, loaded with
psql's `\copy`:

```sql
-- changes/countries/deploy.sql
BEGIN;
CREATE TABLE countries (code text PRIMARY KEY, name text NOT NULL, note text);
\copy countries (code, name, note) from 'data/countries.csv' with (format csv, header true)
COMMIT;
```

The file ships in the package and is part of the change's hash. At run time,
each engine uses its bulk path (`COPY … FROM STDIN` on Postgres, a prepared
`INSERT` on SQLite), inside the script's transaction. Values are text, and the
database casts them to the column types. An unquoted empty field is `NULL` and
a quoted one (`""`) is an empty string; `null 'NA'` picks another marker.

- Only `from` a file, in the change's directory. `format csv` and the column
  list are required, so the script still runs in `psql` and the file's column
  order is explicit.
- Options: `header`, `delimiter`, `quote`, `null`, `encoding 'UTF8'`. Files
  must be UTF-8.
- Without `BEGIN` around it, the copy is wrapped in a transaction of its own,
  so a bad row loads nothing. Errors name the file and line.

## Order independence: expand, then contract

Most order problems come from two changes touching the same object without
knowing about each other. These habits avoid them:

- **Additive first.** Add columns, tables and indexes. Removing or renaming
  something other changes may use is a separate, later change: expand and
  contract.
- **No renames.** Add the new name, move readers over, then drop the old one in a
  later release.
- **No `CASCADE`.** It silently drops objects another change created. Drop
  dependents explicitly, so a missing one fails loudly.
- **Small, focused changes.** One concern per change, with honest `requires`.
- **Views, functions and grants through revisions.** Use `runway rework`
  instead of editing a released change (see below).
- **Column order is order.** Two independent changes adding columns to the same
  table give different column orders depending on which ran first. If that
  matters (e.g. `SELECT *`, `COPY` without a column list), make one require the
  other.

## Verify scripts

A verify script checks that the **schema** is right. It is read-only, has no side effects, and is safe to
run against production. It fails by raising an error:

```sql
BEGIN;
SELECT id, email FROM users WHERE false;                  -- columns exist
SELECT 'normalize_email(text)'::regprocedure;            -- function signature (Postgres)
SELECT 1/(has_table_privilege('web', 'users', 'SELECT'))::int;  -- grant (Postgres)
ROLLBACK;
```

Don't check data, and don't call functions with side effects.

A change's verify runs right after its deploy. If it fails, the deploy has
already committed, so Runway runs the change's revert script and records the
change as failed; the next `runway up` deploys it again from scratch. Without a
revert script, or if the revert fails too, the change is left for
`runway resolve`, and later runs stop until you've checked the database and
settled it.

After every migration, Runway re-runs the verify scripts of the **end points**:
the unreleased changes that nothing depends on, plus the targets of the latest
released plan. It doesn't re-verify a change that something depends on, since
that dependent may legitimately have changed what the earlier change created. For the
same reason, a revision replaced by a later one (`runway rework`) isn't re-verified. Two changes
with no path between them were written independently, so neither may break the
other. When re-verifying fails, `runway up` exits 1, and the changes stay applied.

## Database tests

`tests/**/*.sql` holds tests of the **current** schema's behaviour: constraints,
triggers, functions, row-level security. A test fails if a statement raises an
error or returns rows, and the rows it returns are the failures:

```sql
-- tests/users_email_lowercase.sql: a trigger stores emails in lower case
INSERT INTO users (id, email) VALUES (1, 'A@Example.com');
SELECT email AS not_lowercased FROM users WHERE id = 1 AND email <> lower(email);
```

Each file runs inside `BEGIN … ROLLBACK`. Tests are never packaged, and client
libraries can't run them.

```bash
runway up --url sqlite://dev.db && runway test --url sqlite://dev.db
```

## Released changes: plans and revisions

`runway add plan v1.0` cuts a release from the current end points.
`runway lock v1.0` records every change it contains, with hashes, in
`plans/v1.0/plan.lock`. From then on those changes are frozen. Editing one is
a build error, so fix forward with a new change.

To redefine a released view, function or grant, use a new **revision**:

```bash
runway rework active_users
```

This freezes the released version in `changes/active_users@1/` and bumps
`changes/active_users/` to revision 2. It also prefills the new revert script with
revision 1's deploy script, which is the right revert for `CREATE OR REPLACE` objects. Edit
the deploy script. Fresh databases run every revision in order.

## Unreleased changes: edit in place, then rebase

Unreleased changes can be edited freely, including their `requires`. A database
that already applied the old version refuses to migrate until you run:

```bash
runway rebase --url sqlite://dev.db --dry-run   # see what it would revert
runway rebase --url sqlite://dev.db
```

Rebase reverts everything applied since the first edited change, newest first,
using the revert scripts those changes were applied with, from the working tree or
git history. Then it applies the project again. Revert scripts may drop data, so
rebase is for development databases only. Apps that migrate on startup refuse to
start instead, since the library has no rebase.

## Checking in CI

`runway check` catches order dependence before it's merged:

1. **Fresh run:** the branch's project on an empty database.
2. **Upgrade run:** the base branch's project, then the branch's on top. This is
   what existing development and staging databases will do.
3. The two schemas are compared, including column order, indexes, constraints,
   views, functions, triggers, enums, policies and privileges.
4. Re-verify failures are reported.
5. `tests/` runs against the upgraded database.

```bash
runway check --base origin/main --url postgres://postgres@localhost/postgres
```

On Postgres, `check` creates and drops two scratch databases on the given
server. SQLite runs in memory and needs no URL. If the branch edits an
unreleased change that the base already has, `check` points out that merging
will need `runway rebase` on development databases.

Require branches to be up to date before merging (or use a merge queue), so each
change is checked in the order it will actually merge.

### GitHub Actions

```yaml
name: migrations
on: pull_request

jobs:
  check:
    runs-on: ubuntu-latest
    services:
      postgres:
        image: postgres:18
        env:
          POSTGRES_PASSWORD: postgres
        ports: ["5432:5432"]
        options: >-
          --health-cmd pg_isready --health-interval 5s --health-retries 10
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0          # check --base needs the base branch's history
      - name: Install runway
        run: cargo install runway-cli   # or download a release binary
      - name: Check migrations
        env:
          DATABASE_URL: postgres://postgres:postgres@localhost:5432/postgres
        run: runway check --base origin/${{ github.base_ref }}
      - name: Check the committed package is current
        run: runway package --exploded --check --output migrations/
```

The last step is for projects that commit a built package, e.g. Go apps that
embed it with `//go:embed`. It fails if someone changed a migration without
rebuilding the package. A package built by an older Runway still counts as
current when its `runway_version` is semver-compatible with the one checking
(0.1.x with 0.1.y, 1.x with 1.y), and nothing else differs.
