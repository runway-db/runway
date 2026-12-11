# Changelog

## [0.3.0](https://github.com/runway-db/runway/compare/v0.2.1...v0.3.0) (2026-12-11)


### ⚠ BREAKING CHANGES

* MigrateError has a new variant, UnverifiedDeploy.
* Adapter has a new required method, existing_tables, Options a new field, allow_existing_tables, and MigrateError a new variant, UntrackedDatabase. Applying to a database with tables but no history now fails unless allow_existing_tables is set.
* runway-db no longer has a `cli` feature or a `runway` binary. Install the command with `cargo install runway-cli`.
* `runway up` fails on a database with tables but no Runway history. Pass --force to apply anyway, or record existing changes with `runway baseline`.
* ChangeManifest has a new public field, requires, and PackageError a new variant, UnknownChange. Packages whose verify_after names a change missing from the sequence no longer load.
* on Postgres, _runway_history and _runway_lock now live in the `runway` schema. A database migrated by 0.1.0 must move its tables with the ALTER TABLE ... SET SCHEMA statements Runway prints, or keep them in place with --history-schema / PostgresAdapter::history_schema.
* Adapter has a new required method, copy. Adapters implemented outside runway must add it.

### Features

* \copy, run as bulk loads ([f3ee431](https://github.com/runway-db/runway/commit/f3ee43137ee58226e6f18eecb7dd1165c890bf45))
* apply refuses a database with tables but no history ([edc32d6](https://github.com/runway-db/runway/commit/edc32d640102fb223b8d3e584e4feab58ae7ecdb))
* baseline verifies only the end points of what it records ([28b613e](https://github.com/runway-db/runway/commit/28b613e0d1d20a6481a48878ac18a3c49059cf0b))
* connect to Postgres over TLS ([acf9ce4](https://github.com/runway-db/runway/commit/acf9ce4ada29380ba246272564ca6744773a4a49))
* keep Runway's Postgres tables in their own schema ([0a69176](https://github.com/runway-db/runway/commit/0a6917690f483d7188939598ee05e740130e9730))
* revert a change whose verify fails after its deploy ([55a85e4](https://github.com/runway-db/runway/commit/55a85e44a378e9a288b862879d4d991bece5f92c))
* run-time variables from RUNWAY_SET_&lt;NAME&gt; environment variables ([be4505e](https://github.com/runway-db/runway/commit/be4505eb58ad545e00a750e2398b26dc259f3286))
* up refuses tables without history unless --force ([36b8067](https://github.com/runway-db/runway/commit/36b8067f948724a9aa100e3bfc7d9ad0e4705755))


### Bug Fixes

* package --check accepts a semver-compatible runway_version ([0fab809](https://github.com/runway-db/runway/commit/0fab809933439007135a0d4fbc05b86b8f84726f))
* verify_after names reworked changes, without superseded revisions ([02beac2](https://github.com/runway-db/runway/commit/02beac28f03e0338be6e7064978556df830147f3))


### Build System

* move the CLI into its own runway-cli crate ([d3a59a7](https://github.com/runway-db/runway/commit/d3a59a77838ca5ee8c0b25f2af5433cb31ce6c8d))

## [0.2.1](https://github.com/runway-db/runway/compare/v0.2.0...v0.2.1) (2026-12-11)


### Features

* connect to Postgres over TLS ([acf9ce4](https://github.com/runway-db/runway/commit/acf9ce4ada29380ba246272564ca6744773a4a49))
* run-time variables from RUNWAY_SET_&lt;NAME&gt; environment variables ([be4505e](https://github.com/runway-db/runway/commit/be4505eb58ad545e00a750e2398b26dc259f3286))

## [0.2.0](https://github.com/runway-db/runway/compare/v0.1.0...v0.2.0) (2026-12-10)


### ⚠ BREAKING CHANGES

* MigrateError has a new variant, UnverifiedDeploy.
* Adapter has a new required method, existing_tables, Options a new field, allow_existing_tables, and MigrateError a new variant, UntrackedDatabase. Applying to a database with tables but no history now fails unless allow_existing_tables is set.
* runway-db no longer has a `cli` feature or a `runway` binary. Install the command with `cargo install runway-cli`.
* `runway up` fails on a database with tables but no Runway history. Pass --force to apply anyway, or record existing changes with `runway baseline`.
* ChangeManifest has a new public field, requires, and PackageError a new variant, UnknownChange. Packages whose verify_after names a change missing from the sequence no longer load.
* on Postgres, _runway_history and _runway_lock now live in the `runway` schema. A database migrated by 0.1.0 must move its tables with the ALTER TABLE ... SET SCHEMA statements Runway prints, or keep them in place with --history-schema / PostgresAdapter::history_schema.
* Adapter has a new required method, copy. Adapters implemented outside runway must add it.

### Features

* \copy, run as bulk loads ([f3ee431](https://github.com/runway-db/runway/commit/f3ee43137ee58226e6f18eecb7dd1165c890bf45))
* apply refuses a database with tables but no history ([edc32d6](https://github.com/runway-db/runway/commit/edc32d640102fb223b8d3e584e4feab58ae7ecdb))
* baseline verifies only the end points of what it records ([28b613e](https://github.com/runway-db/runway/commit/28b613e0d1d20a6481a48878ac18a3c49059cf0b))
* keep Runway's Postgres tables in their own schema ([0a69176](https://github.com/runway-db/runway/commit/0a6917690f483d7188939598ee05e740130e9730))
* revert a change whose verify fails after its deploy ([55a85e4](https://github.com/runway-db/runway/commit/55a85e44a378e9a288b862879d4d991bece5f92c))
* up refuses tables without history unless --force ([36b8067](https://github.com/runway-db/runway/commit/36b8067f948724a9aa100e3bfc7d9ad0e4705755))


### Bug Fixes

* package --check accepts a semver-compatible runway_version ([0fab809](https://github.com/runway-db/runway/commit/0fab809933439007135a0d4fbc05b86b8f84726f))
* verify_after names reworked changes, without superseded revisions ([02beac2](https://github.com/runway-db/runway/commit/02beac28f03e0338be6e7064978556df830147f3))


### Build System

* move the CLI into its own runway-cli crate ([d3a59a7](https://github.com/runway-db/runway/commit/d3a59a77838ca5ee8c0b25f2af5433cb31ce6c8d))
