# Runway
> Let your database take flight.

Runway is a modern, decentralized database migration tool designed for flexibility, safety, and multi-engine support. Unlike traditional migration tools that rely on a single, fragile sequence of files, Runway uses a Directed Acyclic Graph (DAG) to determine the correct execution order of your changes.

## Features

- **Decentralized Management**: No more merge conflicts on a central `migrations.sql` or numbering files `001`, `002`, etc.
- **DAG-based Discovery**: Changes explicitly state their requirements, and Runway calculates the correct order.
- **Multi-Engine Support**: Write engine-specific SQL (e.g., `deploy.postgres.sql` and `deploy.sqlite.sql`) within the same change.
- **Plans & Locking**: Group changes into named "Plans" (like releases) and lock them to ensure historical integrity via SHA-256 hashing.
- **ZIP Packaging**: Compile migrations into a portable ZIP archive for deployment.
- **Polyglot Ecosystem**: While the CLI is built in Rust, Runway is designed to be cross-platform. Packaged migrations can be consumed by libraries in Rust, .NET, JVM languages, Python, and more.
- **Sync & Async Runtime**: Use Runway as a standalone CLI or embed it into your application.

## Core Concepts

### Changes
A **Change** is a single unit of migration. It lives in its own directory under `changes/` and contains:
- `change.toml`: Defines the change's metadata and dependencies.
- `deploy.sql`: The SQL to apply the change.
- `revert.sql`: (Optional) The SQL to undo the change.
- `verify.sql`: (Optional) SQL to verify the change was applied correctly.

### Plans
A **Plan** is a collection of target changes and/or other plans. It represents a milestone in your database schema (e.g., `@v1.0`). Plans can be "locked," creating a `plan.lock` file that stores the hashes of all dependencies to prevent accidental tampering with applied history.

### The Graph
Runway scans your `changes/` and `plans/` directories, analyzes the `requires` fields, and builds a dependency graph. When you run `up`, Runway traverses this graph to ensure everything is applied in the correct order.

## Installation

```bash
cargo install runway-cli
```

That installs the `runway` command. From a checkout, use `cargo install --path cli`. The library is the separate `runway-db` crate (imported as `runway`).

Or install a signed release binary (Linux x64 and arm64, macOS arm64, Windows x64) with [packslip](https://packslip.dev), which checks it against the signature this repository's release workflow made:
```bash
packslip install runway-db/runway
```
The archives are also attached to each `runway-cli-v…` release on GitHub. The Linux binaries need glibc 2.39 or newer.

Or run the container image (amd64 and arm64), which works in `/work`:
```bash
docker run --rm -v "$PWD:/work" ghcr.io/runway-db/runway:latest up --url "postgres://app@db/app?sslmode=verify-full"
```
Tags are released versions (`0.2.1`), minor versions (`0.2`) and `latest`. The image is rebuilt when its distroless base image gets updates, so a version tag can move to a new image; pin a digest to stay on one image.

## CLI Usage

### 1. Initialize a Project
Scaffold a new Runway project in the current directory, targeting the listed engines:
```bash
runway init --engine postgres,sqlite --name app
```
The name identifies this project's changes in the history table, and in other projects that depend on it.

### 2. Add a Change
Create a new migration named `create_users`:
```bash
runway add change create_users
```
Its `requires` are filled in with the graph's current end points (changes and plans nothing depends on yet), so forgetting a dependency doesn't happen. Override with `--requires a,b` or `--no-requires`, or set `[defaults] requires = "none"` in `runway.toml`. The scripts start from templates that open and commit their own transaction (or explain why not, on MySQL).

### 3. Apply Migrations
Apply all pending migrations straight from the project (the engine comes from the URL):
```bash
runway up --url "sqlite://dev.db"
runway up --url "postgres://app@localhost/app" --set app_role=web
runway status --url "sqlite://dev.db"
```
Scripts own their transactions: wrap them in `BEGIN; … COMMIT;` where the engine supports transactional DDL. `--set` fills in run-time variables written psql-style as `:"app_role"` (an identifier) or `:'label'` (a string literal); `RUNWAY_SET_app_role=web` in the environment does too.

Postgres URLs (or libpq `key=value` strings, with `--engine postgres`) take libpq's TLS settings, `sslmode` and `sslrootcert`, or `PGSSLMODE` and `PGSSLROOTCERT` from the environment:
- `disable` turns TLS off.
- `prefer` (the default) and `allow` use TLS when the server offers it, without checking its certificate.
- `require` always uses TLS. Like libpq, it checks the certificate only when there's a root certificate: `sslrootcert`, or `~/.postgresql/root.crt`.
- `verify-ca` checks that the certificate chains to a trusted root.
- `verify-full` also checks that it names the host. Use it for databases reached over a network you don't control:
  ```bash
  runway up --url "postgres://app@db.example.com/app?sslmode=verify-full"
  ```

The trusted roots are those in `sslrootcert`'s file. With `sslrootcert=system`, or no `sslrootcert` in the verify modes, they are the operating system's; libpq would need a root file there. Client certificates (`sslcert`, `sslkey`) aren't supported yet.

### 4. Create a Plan
Group recent changes into a versioned plan:
```bash
runway add plan v1.0
```
Its `parent` is the latest plan and its `targets` are the current end points; edit `plans/v1.0/plan.toml` to change them.

### 5. Lock a Plan
Freeze the state of a plan for production:
```bash
runway lock v1.0
```

### 6. Package for Deployment
Bundle your migrations into a ZIP file for your production environment:
```bash
runway package --output migrations.zip
runway package --release --output migrations.zip   # everything must be in locked plans
runway package --exploded --check --output migrations/  # is the committed package current?
```

### 7. Revert Changes
Roll back the database to a specific state:
```bash
runway down --url "sqlite://dev.db" --to create_users
```

### 8. Rework a Released Change
Released changes are frozen. To redefine a view, function or grant after release, start a new revision:
```bash
runway rework active_users
```
This keeps the released revision in `changes/active_users@1/`, bumps `changes/active_users/` to revision 2, and prefills its revert script with revision 1's deploy script. Fresh databases run every revision in order. Reverting revision 2 leaves revision 1 applied.

### 9. Rebase a Development Database
Unreleased changes can be edited in place. `up` never re-applies them on its own, since that means running revert scripts. When a database already has an edited change, rebase it explicitly:
```bash
runway rebase --url "sqlite://dev.db" --dry-run
runway rebase --url "sqlite://dev.db"
```
It reverts everything applied since the first edited change, newest first, then applies the project again. Each revert script is found by the hash recorded when it was applied: the current script, or a version from git history. Released changes are never touched.

### 10. Take Over From Another Tool
For a database another tool (e.g. Sqitch) already migrated, record changes as applied without running them. Verify scripts run first to confirm the schema matches, for the end points of what's being baselined (a later change may have altered what an earlier one's verify checks):
```bash
runway baseline --url "postgres://…" --to create_users
```
Until then, `up` refuses a database that has tables but no Runway history, since it would run every change again. Pass `--force` to apply anyway (`allow_existing_tables` in the library).

If a run is interrupted mid-script, or a change's verify fails and it can't be reverted, `runway resolve <change> --applied|--failed` settles it after you've checked the database, and `runway unlock --yes` removes a lock whose owner is gone.

## Integration

Runway can be used as a standalone CLI for any project, or embedded directly into your application.

### Rust Example (Library)

If you are using Rust, you can use the `runway` crate to run migrations on startup:

```rust
use runway::{Migrator, Package, adapters::SqliteAdapter};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = rusqlite::Connection::open("prod.db")?;
    let package = Package::load("migrations.zip")?;

    let mut migrator = Migrator::new(SqliteAdapter::new(&mut conn), [&package]);
    migrator.blocking().apply(None)?;
    Ok(())
}
```

The core is async: with `tokio-postgres`, use `TokioPostgresAdapter` and `migrator.apply(None).await`.

On Postgres, Runway keeps its tables (`_runway_history`, `_runway_lock`) in a `runway` schema, out of reach of roles granted access to the app's schemas. Choose another with `--history-schema` or `PostgresAdapter::history_schema`, and give each deployment of a package into a different schema its own. `--restrict-history` (`restrict_history(true)`) also revokes other roles' privileges on those tables on every run, for history kept in a shared schema. Upgrading from 0.1.0, which kept the tables on the `search_path`: Runway refuses to start a second history and prints the `ALTER TABLE … SET SCHEMA` statements that move the old one.

If your deploy role is itself named `runway`, Postgres's default `search_path` (`"$user", public`) puts its unqualified tables into the `runway` schema too. Runway warns about this, and later runs with another `--history-schema` are refused because they find the `runway` history. Give the role its own search path (`ALTER ROLE runway SET search_path = public`) or pick another history schema.

## Project Structure

- `runway.toml`: Project configuration: `name`, `engines`, `[vars]` (variable defaults) and `[dependencies]` (packages this one builds on).
- `changes/`: Directory containing individual change folders.
- `plans/`: Directory containing plan folders and lockfiles.
- `_runway_history`: Internal table created in your database to track applied migrations.

- [Package Format](docs/package-format.md): Technical details of the portable ZIP migration package.
- [Writing Migrations](docs/writing-migrations.md): Transactions, variables, order independence, verify scripts, database tests, revisions, rebase, and checking in CI.
- [Deploying Migrations as a Container](docs/deploying.md): An image of your migrations, run as a Kubernetes Job before your application (Argo CD, Helm).
- [Client Library Guide](docs/client-library-guide.md): Instructions for implementing Runway SDKs in other languages.

## Development

The repository is a workspace: the `runway-db` library at the root and the `runway-cli` command in `cli/`. The integration tests need the build and driver features:

```bash
cargo test --workspace --features full
```

The Postgres tests use the server in `DATABASE_URL` if it's set, and skip otherwise. Add the `integration-tests` feature to have them start a `postgres:18` container instead (Docker, or Podman through `DOCKER_HOST`):

```bash
cargo test --workspace --features full,integration-tests
```

## License

MIT OR Apache-2.0
