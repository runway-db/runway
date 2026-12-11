# Deploying migrations as a container

Ship your migrations as an image that runs `runway up` once, as a Kubernetes
Job before your application rolls out: an Argo CD sync wave, a Helm hook, or
a plain Job your pipeline waits on. The image holds a built release package,
so its digest says exactly which migrations it applies.

## Build the image

Add a `Dockerfile` to your Runway project:

```dockerfile
FROM ghcr.io/runway-db/runway:0.2 AS package
COPY . /work
RUN ["runway", "package", "--release", "-o", "/tmp/app.runway"]

FROM ghcr.io/runway-db/runway:0.2
COPY --from=package /tmp/app.runway /app.runway
CMD ["up", "-p", "/app.runway"]
```

- `--release` refuses changes outside a locked plan, so only what you've
  released ships. Lock plans (`runway lock`) before building the image.
- Use the same `ghcr.io/runway-db/runway` tag in both stages. `0.2` follows
  0.2.x releases, and their base-image security updates; a full version
  (`0.2.1`) or a digest pins one build.
- The image's entrypoint is `runway`. `CMD` is only the default: the Job can
  run any command, such as `status -p /app.runway`.
- A `.dockerignore` with `*.db` and `.git` keeps local files out of the
  build.

If your project has `[dependencies]`, the image needs their packages too.
Build from a context that holds every project, at the paths the
dependencies name, and package each one:

```dockerfile
# docker build -f app/Dockerfile .  (from the directory holding app/ and core/)
FROM ghcr.io/runway-db/runway:0.2 AS package
COPY app /work/app
COPY core /work/core
RUN ["runway", "package", "-p", "/work/app", "--release", "-o", "/tmp/app.runway"]
RUN ["runway", "package", "-p", "/work/core", "--release", "-o", "/tmp/core.runway"]

FROM ghcr.io/runway-db/runway:0.2
COPY --from=package /tmp/app.runway /tmp/core.runway /
CMD ["up", "-p", "/app.runway", "--package", "/core.runway"]
```

## Several packages

`up` applies every package it's given, not only the one in `-p`, ordering
dependencies first. `-p` marks the main package, which only matters for
`--to`. So one image can carry several independent packages, applied in one
run under one lock:

```dockerfile
CMD ["up", "-p", "/billing.runway", "--package", "/orders.runway"]
```

Several images can migrate one database too, such as a Job per service:
each run checks only the packages it carries, they share the history table,
and the lock makes overlapping runs take turns.

**A package that several images carry must be the same version in all of
them.** Once one Job applies a newer copy of a shared package, say `core`, a
Job whose image has an older copy fails on every run:

```
Error: the database has change `c2` of package `core`, which the package doesn't contain (the database is ahead of the package)
```

and keeps failing until its image is rebuilt with the new `core`. A Job
can't leave `core` out either, since its own package depends on it. So:

- **Prefer one migrations image per database**, carrying every package that
  migrates it. Releasing any of them means rebuilding that one image.
- **With an image per service**, release a shared package by rebuilding
  every image that carries it, and deploy them together.

## Configure it from the environment

The Job sets everything through environment variables, so one image serves
every environment:

| Variable | What it sets |
| --- | --- |
| `DATABASE_URL` | The database (`--url`). |
| `RUNWAY_SET_<NAME>` | Run-time variable `<NAME>` (`--set NAME=VALUE`). `--set` wins when both are given. |
| `RUNWAY_HISTORY_SCHEMA` | Postgres: the schema for Runway's own tables (`--history-schema`). |
| `RUNWAY_RESTRICT_HISTORY` | Postgres: `true` revokes other roles' privileges on Runway's tables (`--restrict-history`). |
| `PGSSLMODE`, `PGSSLROOTCERT` | TLS, when the URL doesn't set `sslmode` or `sslrootcert`. |

Over a network you don't control, use `sslmode=verify-full`. The image
trusts the usual public certificate authorities. For a private one, mount
its certificate and point `sslrootcert` at it.

## Run it with Argo CD

Make the Job a `Sync` hook in a sync wave before your application's: Argo CD
applies lower waves first and waits for each hook to finish. Being a hook,
it's created again on every sync; a plain Job couldn't be changed once it
exists.

```yaml
apiVersion: batch/v1
kind: Job
metadata:
  name: app-migrate
  annotations:
    argocd.argoproj.io/hook: Sync
    argocd.argoproj.io/sync-wave: "-1"
    argocd.argoproj.io/hook-delete-policy: BeforeHookCreation
spec:
  backoffLimit: 0
  activeDeadlineSeconds: 1800
  template:
    spec:
      restartPolicy: Never
      securityContext:
        runAsNonRoot: true
        seccompProfile:
          type: RuntimeDefault
      containers:
        - name: migrate
          image: registry.example.com/app-migrations@sha256:...
          env:
            - name: DATABASE_URL
              valueFrom:
                secretKeyRef:
                  name: app-db
                  key: url
            - name: RUNWAY_SET_app_role
              value: web
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities:
              drop: [ALL]
```

- The `app-db` Secret must exist before wave `-1`: give it a lower wave, or
  manage it outside the application.
- Put your Deployments in wave `0` or later, so they roll out only after the
  migrations succeed. If the Job fails, the sync stops there.
- With `PreSync` instead of `Sync`, the Job runs before Argo CD applies
  anything in the application, so the Secret can't be part of it.

With Helm, the same Job works as a hook: annotate it
`helm.sh/hook: pre-install,pre-upgrade` and
`helm.sh/hook-delete-policy: before-hook-creation`. Argo CD maps those
annotations to its own hooks.

## When a run fails

- **`backoffLimit: 0`**: don't retry. A failed deploy is recorded as failed
  (or reverted, when its verify fails), and running it again unchanged would
  fail the same way. Fix the migration, release a new image, and sync again.
- **Concurrent runs** wait for Runway's lock, up to `--lock-timeout` (300
  seconds by default), so two syncs can't migrate at once. A run killed
  mid-way, for example by `activeDeadlineSeconds`, leaves its lock row until
  the next run notices it's stale (Postgres) or someone runs `runway unlock`.
- **A change left running** (interrupted, or deployed but unverified) stops
  every later run with "didn't finish" until someone settles it with
  `runway resolve`, from a shell with access to the database. The Job's logs
  say which change.
- **A database with tables but no Runway history** is refused, since another
  tool probably migrated it. Record what it already has with
  `runway baseline` once, rather than passing `--force` from the Job.
