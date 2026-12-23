# aur-operator design

Status: draft, v1alpha1. This document pins the contracts the pieces build
against. Change the contract here first, then the code.

## Goal

The AUR packages a host uses are built ahead of time in a Kubernetes cluster
and served as a signed pacman repository. Then `pacman -Syu` installs them
like any repo package and never waits on a local compile.

There is no `add` command. A pacman hook reports what a host has installed, and
everything else follows from that report.

## Decisions

These come from the design discussion (session `49f10f44`):

- **Kubernetes is the control plane.** State lives in custom resources that a
  controller reconciles. Retries, status, events and logs come from Kubernetes.
- **"Pluggable" means the builder image contract.** The image takes plain
  inputs and produces plain outputs. A Job runs it in the cluster, and
  `podman run` runs it on a laptop. There are no other execution backends.
- **Use ecosystem formats at the edges.** The report is a plain package list,
  and custom PKGBUILDs come from a git repo in paru's `[pkgbuilds]` layout. The
  CRDs hold only the controller's own state.
- **Only the publisher holds the signing key.** Builds are unsigned, so a
  malicious PKGBUILD never sees the key.
- **No full mirror.** Measurements showed it saves minutes per year. A small
  snapshot pin proxy for the official repos comes after the MVP.
- **One monorepo**: a Rust workspace with a crate per piece (see
  [Repository layout](#repository-layout)).
- **Several hosts from the start.** Reports carry a host and a profile, and
  each profile gets its own repo. For one host this costs nothing.
- **The review gate stays open.** `Package` has a field that the gate can set
  later. The MVP doesn't use it.

## Pieces

```
 host                                cluster
┌──────────────┐  report   ┌──────────────────────────────────────────────┐
│ pacman hook  │──────────▶│ intake ──▶ PackageSet (one per host)          │
│ + reporter   │  HTTPS    │                │                              │
└──────────────┘           │                ▼                              │
       ▲                   │ controller ──▶ Package (one per pkgbase and   │
       │                   │                │       profile)               │
       │                   │                ▼                              │
       │                   │            PackageBuild ──▶ Job (builder image)│
       │                   │                                  │ upload     │
       │  pacman -Syu      │                                  ▼            │
       └───────────────────│──────────────────────────── publisher        │
            (signed repo)  │                  sign, repo-add, serve        │
                           └──────────────────────────────────────────────┘
```

| Piece | Runs where | Does |
|---|---|---|
| Reporter | each host | pacman hook and a small binary that sends the report |
| Intake | cluster | authenticates hosts, writes their report into a `PackageSet` |
| Controller | cluster | derives `Package`s, watches the AUR, creates `PackageBuild`s and Jobs |
| Builder image | Job pod | builds one pkgbase at one commit, uploads the unsigned result |
| Publisher | cluster | checks and signs uploads, runs `repo-add`, serves the repo |

Intake, controller and publisher start as modules of one binary
(`aur-operator`). They talk only through the CRDs and HTTP contracts below,
so they can be split later.

## 1. Report

### What the reporter sends

The reporter sends the host's **AUR-sourced packages**. That is the union of:

1. foreign packages: `pacman -Qm`;
2. installed packages from the aur-operator repo:
   `pacman -Sl aur-operator`, the lines marked `[installed]`.

Part 2 matters. Once a package is served from our repo, it is no longer
foreign, so `pacman -Qm` stops listing it. Without part 2, a package would
leave the report as soon as the handover worked, and the controller would
stop building it.

### Format

The body is plain text in the exact output format of `pacman -Qm`: one package
per line, the name and the installed version separated by one space.

```
paru 2.0.4-1
visual-studio-code-bin 1.96.2-1
zfs-dkms 2.2.7-1
```

- Encoding UTF-8, lines end in `\n`. Empty lines are ignored.
- Lines are sorted by name. Names are unique.
- Versions are pacman versions: `[epoch:]pkgver-pkgrel`.

The body carries no metadata, so it stays usable outside aur-operator:
`cut -d' ' -f1 report | pacman -S -` or `aur sync -` read it as is.

### Transport

```
PUT /api/v1/reports/{host}?arch={arch}&profile={profile}
Authorization: Bearer {host token}
Content-Type: text/plain; charset=utf-8

{body}
```

- `host`: the host name, a DNS label (`[a-z0-9-]{1,63}`). It names the
  `PackageSet`.
- `arch`: `uname -m`, e.g. `x86_64`.
- `profile`: the build profile this host wants, e.g. `znver4`. It must name a
  `BuildProfile` (see below). The reporter reads it from its config file.
- The token is per host. Intake keeps a Secret that maps token hashes to host
  names, and refuses a report for any other host. Hosts never hold Kubernetes
  credentials.
- Each report replaces the previous one. The same report twice is a no-op.

Responses: `204` stored, `400` bad body or unknown profile, `401`/`403` bad
token or wrong host.

### When

A pacman hook runs the reporter after every transaction:

```ini
[Trigger]
Operation = Install
Operation = Upgrade
Operation = Remove
Type = Package
Target = *

[Action]
Description = Reporting AUR packages to aur-operator...
When = PostTransaction
Exec = /usr/bin/aur-operator-report
```

The reporter must not fail the transaction. If the server can't be reached, it
prints a warning and exits 0. The next transaction sends the report again.

## 2. Custom resources

API group `aur-operator.bo0tzz.me`, version `v1alpha1`. The controller derives
every resource except `BuildProfile` and `PackageSource`. Nobody writes a
`Package` by hand.

All resources are namespaced, in the operator's namespace, except where noted.

### BuildProfile (cluster-scoped, written by the admin)

One per target. Each profile gets its own repo.

```yaml
apiVersion: aur-operator.bo0tzz.me/v1alpha1
kind: BuildProfile
metadata:
  name: znver4
spec:
  arch: x86_64
  # Appended to the builder's default makepkg.conf.
  # Set -march explicitly; "native" would mean the build node's CPU.
  makepkgConf: |
    CFLAGS="-march=znver4 -O2 -pipe -fno-plt -fexceptions"
    CXXFLAGS="$CFLAGS"
    RUSTFLAGS="-C target-cpu=znver4"
  # Optional: scheduling for the build pods.
  nodeSelector: {}
  resources: {}
```

The repo for profile `P` and arch `A` is served at `/repo/P/A/`, and its
database is named `aur-operator`. A host's `pacman.conf`:

```ini
[aur-operator]
Server = https://aur.example.com/repo/znver4/$arch
```

### PackageSource (written by the admin, optional)

A git repo of custom or patched PKGBUILDs, in paru's `[pkgbuilds]` layout: a
directory tree of PKGBUILD directories, scanned up to `depth` levels. Each
directory with a `PKGBUILD` and a `.SRCINFO` is one pkgbase. A pkgbase found
here takes priority over the AUR, the same way paru masks AUR packages with
its pkgbuilds repos.

```yaml
apiVersion: aur-operator.bo0tzz.me/v1alpha1
kind: PackageSource
metadata:
  name: my-pkgbuilds
spec:
  url: https://github.com/example/pkgbuilds.git
  ref: main        # branch to follow
  path: ""         # optional subdirectory, like paru's Path
  depth: 3
  priority: 100    # higher wins when two sources have the same pkgbase
```

There is no new file format. A `.SRCINFO` must be committed next to each
`PKGBUILD`. The controller doesn't run `makepkg --printsrcinfo` on untrusted
input.

### PackageSet (written by intake)

One per host. It holds the report as is.

```yaml
apiVersion: aur-operator.bo0tzz.me/v1alpha1
kind: PackageSet
metadata:
  name: shiva                 # the host
spec:
  host: shiva
  arch: x86_64
  profile: znver4
  reportedAt: "2026-12-23T12:00:00Z"
  packages:                   # the report body, line by line
    - name: paru
      version: 2.0.4-1
    - name: visual-studio-code-bin
      version: 1.96.2-1
status:
  observedGeneration: 3
  # Report names (pkgnames) mapped to the Package that builds them.
  resolved:
    - name: paru
      package: znver4.paru
  # Names found in no PackageSource and not in the AUR, e.g. local builds.
  unresolved:
    - name: my-local-thing
  conditions: []              # Ready
```

### Package (derived by the controller)

One per pkgbase and profile. Every AUR dependency that a wanted package needs
gets its own `Package`.

Name: `{profile}.{pkgbase}`. A pkgbase may contain characters that object
names can't (`+`, `_`, `@`, upper case). In that case the name is lowercased,
those characters become `-`, and a short hash of the real pkgbase is appended,
e.g. `znver4.gtk2-extra-3f9a`. `spec.pkgbase` always holds the real name.

```yaml
apiVersion: aur-operator.bo0tzz.me/v1alpha1
kind: Package
metadata:
  name: znver4.paru
spec:
  pkgbase: paru
  profile: znver4
  source:
    # aur:           url = https://aur.archlinux.org/{pkgbase}.git, path = ""
    # packageSource: url and path from the PackageSource, path = the directory
    kind: aur                 # aur | packageSource
    packageSource: ""         # name, when kind = packageSource
    url: https://aur.archlinux.org/paru.git
    path: ""
  # Review gate hook (not used in the MVP). When `required` is true, the
  # controller only builds commits up to `approvedCommit`. The gate writes this
  # field with its own server-side-apply field manager, so the controller's
  # applies don't overwrite it.
  review:
    required: false
    approvedCommit: ""
status:
  # Who wants it. Not ownerReferences: those would delete the Package as soon
  # as its last owner goes, and removal needs a grace period.
  wantedBy:
    - kind: PackageSet
      name: shiva
    - kind: Package           # wanted as a dependency
      name: znver4.some-other-pkg
  unwantedSince: null         # set when wantedBy becomes empty
  pkgnames: [paru, paru-debug]   # from .SRCINFO at `upstream.commit`
  dependsOn: [znver4.foo]     # AUR/source dependencies, for build order
  upstream:                   # latest seen in the source
    commit: 0123abcd...
    version: 2.0.4-1
    vcsRef: ""                # for -git packages: upstream ref from git ls-remote
  published:                  # what the repo serves now
    commit: 0123abcd...
    version: 2.0.4-1
    vcsRef: ""
    build: znver4.paru.7
    at: "2026-12-23T12:10:00Z"
  lastBuild:
    name: znver4.paru.7
    phase: Succeeded
  conditions: []              # Ready, Building, BuildFailed, Blocked (waiting on review or deps)
```

Rules for the controller:

- A Package is **wanted** while any `PackageSet` reports one of its pkgnames,
  or another wanted `Package` depends on it. Dependencies are resolved with
  paru's crates (`aur-depends`, `raur`, `alpm`, `srcinfo`). Official repo
  packages are not Packages.
- When `wantedBy` becomes empty, the controller sets `unwantedSince`. After a
  grace period (default 14 days) it deletes the Package and asks the publisher
  to drop its files from the repo. If it is wanted again before then, the
  controller clears `unwantedSince`.
- A build is **due** when `upstream` differs from `published` (version,
  commit, or for VCS packages `vcsRef`), no build for that state is running,
  every `dependsOn` Package is published, and the review gate allows the
  commit.
- Failed builds retry with backoff (default: 3 tries per upstream state).
  After that the Package waits for a new upstream commit.

### PackageBuild (created by the controller, one per build)

Name: `{package}.{n}`. The owning Package is its ownerReference, so it is
deleted along with it. The controller keeps the last few (default 5). It runs
as exactly one Job.

```yaml
apiVersion: aur-operator.bo0tzz.me/v1alpha1
kind: PackageBuild
metadata:
  name: znver4.paru.7
  ownerReferences: [{kind: Package, name: znver4.paru}]
spec:
  package: znver4.paru
  pkgbase: paru
  profile: znver4
  arch: x86_64
  source:
    url: https://aur.archlinux.org/paru.git
    commit: 0123abcd...       # always a full commit hash, never a branch
    path: ""
  version: 2.0.4-1            # expected, from .SRCINFO
  pkgnames: [paru, paru-debug]   # the only package names the publisher accepts
  reason: update              # new | update | vcs | retry | manual
status:
  phase: Running              # Pending | Running | Succeeded | Failed
  job: znver4.paru.7
  startedAt: "..."
  finishedAt: null
  artifacts: []               # package file names, set by the publisher
  logURL: /api/v1/builds/znver4.paru.7/log
  message: ""
```

`phase` becomes `Succeeded` only after the publisher has published the
artifacts. A Job that exits 0 without a successful `finish` call counts as
`Failed`.

## 3. Builder image

The builder image builds one pkgbase at one commit, for one profile. It knows
nothing about the CRDs. Everything it needs comes from env vars and files, so
these two do the same thing:

```sh
kubectl create job ...        # what the controller does
podman run --env-file build.env -v ./config:/config:ro ghcr.io/bo0tzz/aur-operator-builder
```

### Inputs

| Input | Required | Meaning |
|---|---|---|
| `BUILD_SOURCE_URL` | yes | git URL of the PKGBUILD repo |
| `BUILD_SOURCE_COMMIT` | yes | full commit hash to build |
| `BUILD_SOURCE_PATH` | no | directory in the repo holding the PKGBUILD (default: root) |
| `BUILD_UPLOAD_URL` | no | per-build publisher URL, e.g. `https://publisher/api/v1/builds/znver4.paru.7`. Unset: leave the artifacts in `/out` and don't upload |
| `BUILD_UPLOAD_TOKEN_FILE` | with upload | file holding the per-build upload token |
| `/config/pacman.conf` | yes | pacman config. It lists the aur-operator repo for this profile, so AUR dependencies install as normal repo packages. The repo's key is trusted through `/config/keys/` |
| `/config/keys/*.asc` | no | public keys to add and locally sign in the build pod's keyring |
| `/config/makepkg.conf` | no | appended to the image's default `makepkg.conf` (the profile's `makepkgConf`) |
| `/cache/srcdest` | no | if mounted, used as `SRCDEST` |
| `/cache/ccache` | no | if mounted, ccache/sccache directory, and `ccache` is enabled in `BUILDENV` |
| `/out` | no | artifacts are also written here, for local runs |

### What it does

1. Clone `BUILD_SOURCE_URL`, check out `BUILD_SOURCE_COMMIT`, change to
   `BUILD_SOURCE_PATH`.
2. As root: install `depends`, `makedepends` and `checkdepends` from
   `.SRCINFO` with pacman, using `/config/pacman.conf`.
3. As an unprivileged user: `makepkg --noconfirm` (no `-s`: the dependencies
   are already installed). The pod is not privileged and needs no
   `makechrootpkg`: a fresh pod is the clean chroot.
4. Upload the result (below).

It never signs anything, and it receives no secret except its own upload token.

### Outputs

Exit code 0 means the build and the upload succeeded. Anything else is a
failure. With `BUILD_UPLOAD_URL` set, the uploads are:

```
PUT  {BUILD_UPLOAD_URL}/files/{filename}   # each *.pkg.tar.zst, unsigned
PUT  {BUILD_UPLOAD_URL}/log                # full build log; also on failure
POST {BUILD_UPLOAD_URL}/finish             # last call
     {"result": "succeeded" | "failed",
      "files": ["paru-2.0.4-1-x86_64.pkg.tar.zst", ...],
      "message": "..."}
Authorization: Bearer {token}
```

The log is uploaded even when the build fails, and `finish` is sent with
`"result": "failed"`.

## 4. Publisher

The publisher receives builds, checks them, signs them, and serves the repo.

- **Per-build tokens.** The controller creates a random token for each
  PackageBuild and puts it in a Secret that only that Job mounts. The
  publisher accepts uploads for a build only with its token, and only while
  the build is `Running`.
- **It checks before it signs.** On `finish` with `succeeded`, each file must
  be a package whose `.PKGINFO` has a `pkgname` from the build's `pkgnames`,
  `pkgbase` equal to the build's `pkgbase`, `arch` equal to the build's arch
  or `any`, and the expected version. Without this check, a malicious
  PKGBUILD could upload a package named `glibc` and have it signed. VCS
  packages (`-git` and the like) set their version in `pkgver()` at build
  time, so for them the version only has to be newer than the published one.
- **Signing and repo-add.** It writes a detached signature for each package,
  then adds all of a build's packages with one `repo-add --sign --remove`, so
  the repo never shows half a build. The repo database is signed too.
- **Serving.** It serves `/repo/{profile}/{arch}/` as static files: the
  `aur-operator.db`/`.files` databases and their `.sig`, plus the packages and
  their `.sig`. The public key is at `/repo/key.asc`. Clients import it with
  `pacman-key --add` and `pacman-key --lsign-key`.
- **Pruning.** It keeps the current and the previous file of each package, so
  a host that has not refreshed its database yet can still download.
- **Logs.** It keeps build logs at `/api/v1/builds/{build}/log`.
- It records the result in the PackageBuild's status (`artifacts`, `phase`)
  and the Package's `published`.

## Repository layout

```
crates/
  api/          CRD types (kube-rs derive), report format parser and printer
  operator/     the aur-operator binary: intake, controller, publisher
  reporter/     aur-operator-report, the client binary
images/
  builder/      the builder image (Containerfile and entrypoint)
packaging/
  reporter/     PKGBUILD for the reporter and the pacman hook
deploy/         CRDs and manifests
docs/
```

The CRD YAML in `deploy/` is generated from `crates/api`, so the Rust types
are the source of truth for the schema. This document is the source of truth
for what the fields mean.

## Out of scope for the MVP

These are tracked as separate work items:

- Rebuilds on soname and language-version bumps. A later rebuild needs a
  version bump that pacman sees as newer, e.g. `pkgrel` `1` → `1.1`. It will
  add a field to `PackageBuild.spec`.
- The snapshot pin proxy for the official repos.
- The review gate: what it guards against, and who sets
  `Package.spec.review`.
- Starting the server build at first install (paru `PreBuildCommand`).
- Build log streaming and notifications.
