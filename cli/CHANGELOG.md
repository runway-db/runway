# Changelog

## [0.2.2](https://github.com/runway-db/runway/compare/runway-cli-v0.2.1...runway-cli-v0.2.2) (2026-12-11)


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * runway-db bumped from 0.2.1 to 0.3.0

## [0.2.1](https://github.com/runway-db/runway/compare/runway-cli-v0.2.0...runway-cli-v0.2.1) (2026-12-11)


### Features

* connect to Postgres over TLS ([acf9ce4](https://github.com/runway-db/runway/commit/acf9ce4ada29380ba246272564ca6744773a4a49))
* run-time variables from RUNWAY_SET_&lt;NAME&gt; environment variables ([be4505e](https://github.com/runway-db/runway/commit/be4505eb58ad545e00a750e2398b26dc259f3286))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * runway-db bumped from 0.2.0 to 0.2.1

## [0.2.0](https://github.com/runway-db/runway/compare/runway-cli-v0.1.0...runway-cli-v0.2.0) (2026-12-10)


### ⚠ BREAKING CHANGES

* Adapter has a new required method, existing_tables, Options a new field, allow_existing_tables, and MigrateError a new variant, UntrackedDatabase. Applying to a database with tables but no history now fails unless allow_existing_tables is set.
* runway-db no longer has a `cli` feature or a `runway` binary. Install the command with `cargo install runway-cli`.
* `runway up` fails on a database with tables but no Runway history. Pass --force to apply anyway, or record existing changes with `runway baseline`.
* on Postgres, _runway_history and _runway_lock now live in the `runway` schema. A database migrated by 0.1.0 must move its tables with the ALTER TABLE ... SET SCHEMA statements Runway prints, or keep them in place with --history-schema / PostgresAdapter::history_schema.

### Features

* apply refuses a database with tables but no history ([edc32d6](https://github.com/runway-db/runway/commit/edc32d640102fb223b8d3e584e4feab58ae7ecdb))
* keep Runway's Postgres tables in their own schema ([0a69176](https://github.com/runway-db/runway/commit/0a6917690f483d7188939598ee05e740130e9730))
* runway baseline takes --dev-packages ([5e344d9](https://github.com/runway-db/runway/commit/5e344d984f2ab91a858df99c577b3f204d7b01e6))
* up refuses tables without history unless --force ([36b8067](https://github.com/runway-db/runway/commit/36b8067f948724a9aa100e3bfc7d9ad0e4705755))


### Build System

* move the CLI into its own runway-cli crate ([d3a59a7](https://github.com/runway-db/runway/commit/d3a59a77838ca5ee8c0b25f2af5433cb31ce6c8d))


### Dependencies

* The following workspace dependencies were updated
  * dependencies
    * runway-db bumped from 0.1.0 to 0.2.0
