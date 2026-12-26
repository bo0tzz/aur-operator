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

Intake, controller and publisher are modules of one binary (`aur-operator`),
run as two Deployments: `aur-operator controller` (intake and controller) and
`aur-operator publisher`. They talk only through the CRDs and HTTP contracts
below. The controller passes the publisher's in-cluster URL (its Service) to
build Jobs, which upload there and install from its repo. The controller
Deployment can run several replicas: each serves intake, and the holder of
the Lease `aur-operator-controller` runs the planner and reconciler. A
replica that loses the Lease exits and restarts. The publisher can run
several replicas too (see [Artifacts and storage](#artifacts-and-storage)).

Everything a host uses is under one path prefix, `/pacman`, on the public
hostname: the repo and its key under `/pacman/repo/` and the setup page at
`/pacman/setup` (publisher), and reports at `/pacman/reports/` (intake). The
public route sends `/pacman/reports/` to intake and the rest of `/pacman/` to
the publisher. The builders' API, `/api/v1/builds/`, stays outside the
prefix: builders reach it through the publisher's Service, and it is not
routed publicly.

## 1. Report

### What the reporter sends

pacman calls an installed package **foreign** when no sync database in
`pacman.conf` contains it (`pacman -Qm`). That says nothing about the AUR: a
package is foreign only because no configured repo has it. When the
aur-operator repo is added to `pacman.conf`, its packages are in a sync
database like `core` or `extra`, so they are no longer foreign.

The reporter sends the host's **AUR-sourced packages**. That is the union of:

1. foreign packages: `pacman -Qm`;
2. installed packages from the aur-operator repo: the names from
   `pacman -Slq aur-operator` that are also in `pacman -Q`, each with the
   version from `pacman -Q`. Don't take versions from `pacman -Sl`: when the
   repo has a newer version than the one installed, that column shows the
   repo's version (and marks the line `[installed: <local version>]`).

If either command fails, the reporter sends nothing. A partial list would
replace the full one and drop packages.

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
PUT /pacman/reports/{host}?arch={arch}&profile={profile}
Authorization: Bearer {host token}
Content-Type: text/plain; charset=utf-8

{body}
```

- `host`: the host name, a DNS label (`[a-z0-9-]{1,63}`). It names the
  `PackageSet`.
- `arch`: `uname -m`, e.g. `x86_64`.
- `profile`: the build profile this host wants, e.g. `znver4`. It must name a
  `BuildProfile` (see below). The reporter reads it from its config file.
- The token is per host. Each host is a `Host` resource (see below), and the
  controller keeps its token in the Secret `aur-operator-host-{host}`. A token
  is accepted only for its own host: intake refuses a report for any other.
  The token is a ServiceAccount token for intake's audience only: the
  Kubernetes API server refuses it.
- Each report replaces the previous one. The same report twice is a no-op:
  intake doesn't write the PackageSet, so `reportedAt` is when the report
  last changed.

Responses: `200` stored, `400` bad body or unknown profile, `401`/`403` bad
token or wrong host. After a `200` or a `400`, intake writes the outcome into the
Host's status. The `200` body is plain text, one line per package in
this host's set that needs attention, for the hook to print:

```
paru failed: build znver4.paru.7 failed 3 times, waiting for a new commit
foo building: 1.2-1 -> 1.3-1
```

The hook only prints these lines. A host with nothing to report gets an empty
body.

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

### Installing the reporter

The operator builds the reporter itself. A built-in source points at
`packaging/reporter/` in this repo, and every profile's repo always contains
`aur-operator-reporter`, whether or not a host reports it. Setting up a host
needs nothing from the AUR:

1. Add the `[aur-operator]` section to `pacman.conf`, then import and
   locally sign the repo key.
2. `pacman -Syu aur-operator-reporter`.
3. Create a `Host` named after the machine (see [Host](#host-written-by-the-admin)),
   and read its token with
   `kubectl get secret aur-operator-host-{host} -o jsonpath='{.data.token}' | base64 -d`.
4. Run `sudo aur-operator-report setup`. The package's install script says to;
   it can't prompt itself, since pacman scriptlets must not wait for input.
   `setup` takes the server URL and the profile from the `Server` of the
   `[aur-operator]` section in `pacman.conf` (read with `pacman-conf`, so
   `Include`s count), suggests the host name up to its first dot, and asks for
   the token, hidden. It writes `/etc/aur-operator/reporter.conf` (mode 0600),
   a TOML file:

   ```toml
   server = "https://aur-operator.example.com"
   token = "..."
   profile = "znver4"
   host = "shiva"
   # repo = "aur-operator"   # the repo's section in pacman.conf
   ```

   and sends the first report, since the install ran the hook before the
   config existed. A config that was already valid is replaced only once that
   report succeeds. Run again, it offers the current host, and keeps the
   current token if none is typed while the server and host are unchanged. For scripted setups, `--host` and
   `--token-file` (`-` for stdin) skip the prompts.

The publisher serves these steps, with the right URL and key filled in, at
`/pacman/setup`.

## 2. Custom resources

API group `aur-operator.bo0tzz.me`, version `v1alpha1`. The controller derives
every resource except `BuildProfile`, `PackageSource` and `Host`. Nobody writes a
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
  # Optional: scheduling for the build pods, merged over the defaults below.
  nodeSelector:
    feature.node.kubernetes.io/cpu-cpuid.AVX512F: "true"
  tolerations: []
  priorityClassName: ""
  resources:                  # for the build container
    requests: {cpu: "1", memory: 8Gi}
    limits: {cpu: "4", memory: 8Gi}   # the CPU limit is also the build's job count
  timeout: 3h                 # the Job's activeDeadlineSeconds
```

**The CPU limit sets the default job count.** By default a build runs as
many parallel jobs as its container's CPU limit, rounded up to whole CPUs:
`limits.cpu: "4"` means `make -j4`. It is a default the build tools read
from the environment, so a PKGBUILD that passes its own count
(`make -j$(nproc)`) still gets that one. Memory use grows with the job count, at very roughly 2Gi per job
for C++ and Rust, so size the memory limit along with the CPU limit. Without
a CPU limit the builder sets no count and each tool keeps its own default:
`make` runs one job, and cargo and ninja one per CPU of the node, however
little CPU the build requests. A profile's `makepkgConf` can still set `MAKEFLAGS` itself.
See [Inputs](#inputs) for what the builder sets.

**Builds run natively, with no cross-building.** makepkg has no cross-compile
mode. Arch Linux itself is x86_64 only, and ARM is the separate Arch Linux ARM
project with its own repos and base image. The controller always adds
`kubernetes.io/arch` to the node selector, mapped from pacman's arch name to
Go's (`x86_64` → `amd64`, `aarch64` → `arm64`). pacman, package metadata and
repo paths keep pacman's name. A cluster
without nodes of that arch can't build the profile, and its builds stay
`Pending`. The controller mirrors the build pod's `PodScheduled` condition
into the PackageBuild, so the scheduler's `Unschedulable` reason and message
(e.g. `didn't match Pod's node affinity/selector`) show there. That covers
every reason the scheduler can't place a build, not only the arch. A pod
Kubernetes refuses to create, e.g. one naming a PriorityClass that doesn't
exist, shows as a `FailedCreate` event on the Job instead. ARM support (`aarch64` profiles on an
Arch Linux ARM builder image) can come later without changing the contract.

A profile's `-march` can be newer than some x86_64 nodes. Compiling for it
works on any of them, but a PKGBUILD's `check()` runs the result and fails
with `SIGILL` on a CPU without those instructions. So set `nodeSelector` to
nodes with a capable CPU. Node Feature Discovery labels such as the one above
are one way.

**Default profile.** The Helm chart ships one profile, `x86-64`, with
Arch's own default flags (`-march=x86-64 -mtune=generic`). Its packages match
what the official repos would build, and it runs on any x86_64 node. Tuned
profiles such as `znver4` are opt-in.

The repo for profile `P` and arch `A` is served at `/pacman/repo/P/A/`, and its
database is named `aur-operator`. A host's `pacman.conf`:

```ini
[aur-operator]
Server = https://aur.example.com/pacman/repo/znver4/$arch
```

### PackageSource (written by the admin, optional)

Use a PackageSource for a patched version of an AUR package, a package you
want to pin or hold back, or your own package that isn't on the AUR.

It is a git repo of PKGBUILDs, in paru's `[pkgbuilds]` layout: a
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

### Host (written by the admin)

One per machine that may report, named after its host name (a DNS label).

```yaml
apiVersion: aur-operator.bo0tzz.me/v1alpha1
kind: Host
metadata:
  name: shiva
spec: {}
status:
  lastReportAt: "2026-12-23T12:00:00Z"   # written by intake on each report
  profile: znver4
  arch: x86_64
  packages: 42                # in the last accepted report
  token:                      # written by the controller
    serviceAccountUID: 6f1c...
    issuedAt: "2026-12-23T11:00:00Z"
    expiresAt: "2036-12-21T11:00:00Z"
  conditions: []              # ReportRejected
```

- The controller creates a ServiceAccount `aur-operator-host-{name}`, owned
  by the Host, with no RoleBindings. It requests a token for it
  (`TokenRequest`) with the audience `aur-operator-intake` and a lifetime of
  10 years, and writes it into the Secret `aur-operator-host-{name}` under
  the key `token`. The API server refuses the token, since it is for another
  audience. The controller never reads the Secret: `status.token` records
  the ServiceAccount UID and expiry of the token it wrote.
- Intake checks a token with a `TokenReview` for the intake audience and
  accepts it only from the ServiceAccount the Host of that name owns, while
  the Host isn't being deleted.
- Deleting the Host deletes its ServiceAccount, which revokes the token, and
  its `PackageSet`. To rotate the token, delete the ServiceAccount: the
  controller makes a new one and writes a new token into the Secret.
- An API server can cap token lifetimes (`--service-account-max-token-expiration`).
  Then the token comes out shorter, `status.token.expiresAt` shows when it
  ends, and the controller writes a new one once less than a fifth of its
  lifetime is left. The host then needs the new token.
- `ReportRejected` is `True` when intake refused the host's last
  authenticated report (unknown profile, wrong arch, bad body), with the
  reason in the message, and `False` after an accepted one.
- The spec is empty for now. Reports pick their profile; pinning a Host to
  profiles is left for later.

### PackageSet (written by intake)

One per host. It holds the report as is. Intake makes the Host its owner.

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
e.g. `znver4.gtk2-extra-3f9a`. `spec.pkgbase` always holds the real name. A
BuildProfile's name must be a DNS label (no dots, at most 63 characters), so
the first `.` ends the profile; the controller ignores other profiles.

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
    - kind: Operator          # built in: aur-operator-reporter
      name: aur-operator-reporter
  unwantedSince: null         # set when wantedBy becomes empty
  pkgnames: [paru, paru-debug]   # from .SRCINFO at `upstream.commit`
  dependsOn:                  # AUR/source dependencies, from .SRCINFO at upstream.commit
    - package: znver4.foo
      requirement: foo>=2     # as written in depends/makedepends/checkdepends
  unresolvedDepends: []      # requirements nothing provides; blocks the build
  observedGeneration: 3       # the spec generation the fields above were read for
  upstream:                   # latest seen in the source
    commit: 0123abcd...
    version: 2.0.4-1
    vcsRef: ""                # for -git packages: upstream ref from git ls-remote
  aur:                        # AUR packages: the last read of the AUR, kept across restarts
    lastModified: 1766570000  # the AUR RPC's LastModified when commit was read
    url: https://aur.archlinux.org/paru.git
    commit: 0123abcd...
    checkedAt: "2026-12-23T12:00:00Z"
    srcinfo: "pkgbase = paru\n..."   # .SRCINFO at commit
  staleNeeds: []              # published.needs nothing meets any more; set by the planner
  published:                  # what the repo serves now
    commit: 0123abcd...
    version: 2.0.4-1          # the upstream version; VCS packages: the built one
    vcsRef: ""
    pkgrel: "1.1"             # the build's pkgrel, when it replaced the PKGBUILD's
    build: znver4.paru.7
    at: "2026-12-23T12:10:00Z"
    artifacts:                # see "Artifacts and storage"
      - file: paru-2.0.4-1.1-x86_64.pkg.tar.zst
        url: /pacman/repo/znver4/x86_64/paru-2.0.4-1.1-x86_64.pkg.tar.zst
        digest: sha256:9f86d0...
        size: 4310221
    needs:                    # what the files link against or install into
      - libalpm.so=16-64
      - libc.so=6-64
    provides: []              # sonames of the libraries in usr/lib and usr/lib32
    staleNeeds:               # the build's staleNeeds
      - libalpm.so=15-64
    rebuildRequest: ""        # the build's rebuildRequest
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
  grace period it deletes the Package: 14 days by default, or 1 day if it has
  nothing published, since then there is no build to keep. A published Package
  is deleted only once it has the publisher's finalizer, which drops its
  files from the repo first (see "Publisher"). If it is wanted
  again before then, the controller clears `unwantedSince`. An unwanted
  Package, or one being deleted, is not rebuilt.
- The **upstream state** is `(commit, version, vcsRef)`, with `vcsRef`
  empty for non-VCS packages. A build is **due** when its version or
  `vcsRef` differs from the published one, no build for that state is running, every
  `dependsOn` requirement is met by what the repo publishes now, and the
  review gate allows the commit. A requirement is met by the published
  package's version or one of its `provides`, compared the way pacman does
  (alpm's `vercmp`). So if `bar` starts to need `foo>=2` and the repo still
  has `foo 1`, `bar` waits for `foo 2` to be published. It doesn't wait for
  just any `foo` build.
- **A new commit with the same version is not an update.** That's how
  pacman and paru see it too: `paru -Sua` compares versions only. The
  controller records the commit in `upstream`, but builds it only while
  that version isn't published yet, e.g. a PKGBUILD fix after a failed
  build. A published file's name contains its version, so a rebuild of a
  published version needs a version bump that pacman can see (see
  "Rebuilds" below).
- **Rebuilds.** An official repo moves a library to a new soname (boost,
  icu), or Python, Perl, Ruby or GHC to a new version, and an AUR package
  built against the old one breaks with no new version of its own. So:
  - At publish, the publisher records what the build's packages
    **need** (`published.needs`). One entry is a soname from a `DT_NEEDED`
    entry of an ELF file, in the form makepkg uses for `depends` and
    `provides`: `libboost_filesystem.so.1.93.0` in a 64-bit file is
    `libboost_filesystem.so=1.93.0-64`. Another is a language version from
    an install path: `usr/lib/python3.13/` is `python=3.13`,
    `usr/lib/perl5/5.40/` is `perl=5.40`, `usr/lib/ruby/gems/3.4.0/` is
    `ruby=3.4`, and `usr/lib/ghc-9.6.6/` is `ghc=9.6.6`. Sonames that the
    packages ship themselves are left out. It also records the sonames of
    the libraries in `usr/lib` and `usr/lib32` (`published.provides`).
  - In each planning round the planner checks the needs of each published
    Package against the official sync databases and the `provides` of
    the profile's published Packages. Official packages list their
    libraries in `provides` (`boost-libs` provides
    `libboost_filesystem.so=1.93.0-64`). A soname need is met by an entry of
    the same name and version. A language need is met when the official
    package of that name (`python`) has a version that starts with it
    (`3.13.1`). A need that nothing provides under its name isn't judged:
    glibc, for example, lists no `provides` for its libraries. The needs
    that are no longer met go into `status.staleNeeds`. A publication
    from before v0.4.0 has no `needs`, so its Package is checked only from
    its next publication on; the rebuild annotation brings that forward.
  - A **rebuild** is due when the published version is the upstream one
    and either `staleNeeds` has an entry that the published build's
    `staleNeeds` lacks, or the annotation `aur-operator.bo0tzz.me/rebuild`
    has a value other than the published build's `rebuildRequest`. Each
    build records both values as they were when it was created. So each
    set of stale needs gets one rebuild, and
    `kubectl annotate package znver4.paru aur-operator.bo0tzz.me/rebuild=$(date +%s) --overwrite`
    asks for another one. A prebuilt `-bin` package that still links the old
    library after its rebuild isn't rebuilt again for it.
  - A rebuild's `spec.pkgrel` is the next one after the published file's:
    `1` → `1.1`, `1.1` → `1.2` (makepkg allows `integer[.integer]`). An
    update whose upstream version isn't newer than the published file gets
    one too, e.g. upstream `1.1` after our own `1.1`. A VCS rebuild starts
    from the built version, since `pkgver()` will most likely give it again.
- **VCS packages** (paru's devel suffixes: `-git`, `-svn`, …) set their
  version in `pkgver()` at build time, and the publisher records the built
  version in `published.version`. So for them a build is due when `vcsRef`
  differs from the published one. `vcsRef` is the commit of each git source
  in `.SRCINFO` (following its `#branch=` or `#tag=`, or `HEAD`), from `git
  ls-remote`, joined by `,`. A VCS package with no watched git source goes by
  `commit` instead. Those URLs come from `.SRCINFO`, which anyone can write,
  so the controller follows only http(s) URLs to hosts that resolve to public
  addresses, without redirects, and pins git's connection to the addresses it
  checked (`http.curloptResolve`).
- **The controller goes easy on the AUR**, which resets the connections of
  clients that send it bursts, and allows an address 4000 RPC requests a day.
  - **Resolution reads the AUR's metadata archive**
    (`packages-meta-ext-v1.json.gz`: every package, in the format of the
    RPC's `info` answers), as the AUR asks of bulk users of its RPC. Which
    packages exist and what they provide comes from the archive, so a
    resolution needs no RPC searches. The copy is a cache in the controller's
    state directory, with its ETag. A new controller process asks whether it
    is still current, which costs a 304. After that the controller fetches it
    again once a day, or after an hour when the copy lacks a name that the
    RPC had or couldn't be asked about. A download that fails or isn't an archive keeps the copy. The download isn't an RPC
    request: aurweb counts requests in its RPC handler only, and the AUR
    serves the archive to an address whose RPC requests it answers with 429.
    The parsed archive takes about 100MB, so it is in memory only during a
    planning round. The binary uses jemalloc, which gives that memory back
    to the system within a minute; glibc's allocator keeps about 70MB of it.
  - **The RPC is asked two things.** Once per round, about the AUR bases
    already planned, in one `info` request per 500 bases: their `LastModified` changes on
    every push, and the archive's can be a day old. And about names the
    archive lacks, e.g. a package published since the copy was made. A name
    the RPC doesn't have either isn't asked about again for 6 hours.
  - **RPC requests go one at a time, a second apart. After a 429 none are
    sent for an hour**, or for as long as the answer's `Retry-After` says.
    The pause doubles with each 429 in a row, up to a day: the limit counts a
    day from an address's first request, and requests over it still count. It
    is in memory, so a new leader learns it from its first 429. After any
    other RPC failure the rest of the round doesn't ask it again.
  - **A round without the RPC still plans.** It resolves from the archive.
    A name the archive lacks counts as not found for that round. A wanted
    Package that builds such a name (one planned from the RPC's answer in an
    earlier round) stays as it is, with the Packages it depends on; the rest
    of the profile is planned as usual. Without the
    archive too (no copy, and the download fails), the RPC answers everything
    as before, and a round with neither fails. A controller pointed at
    another RPC endpoint (`CONTROLLER_AUR_RPC_URL`) reads an archive only
    when `CONTROLLER_AUR_ARCHIVE_URL` names one.
  - The controller reads a base's HEAD again (`git ls-remote`) only when its
    `LastModified` changed or the last read is a day old. In a round where
    the RPC didn't give `LastModified`, only the age counts. The controller
    keeps that read and the `.SRCINFO` in `status.aur`, so a restart or
    failover doesn't read every base again.
  - Its git requests to the AUR go one at a time, a second apart. When the
    AUR fails to answer one (a reset, a refusal, a timeout), the controller
    doesn't ask again for 5 minutes, doubling with each failure in a row up
    to an hour. A profile with bases left unread by such a pause stays as it
    is until a later round.
  - `/metrics` counts the RPC requests and the fetches of the archive (see
    [Metrics](#metrics)).
- A requirement on one of the dependency's pkgnames is checked against its
  published version. One met through `provides` only needs the dependency to
  be published, since the provides of the published files aren't recorded.
- In the MVP the review gate allows exactly `approvedCommit`, not its
  ancestors.
- At most `maxConcurrentBuilds` builds run at once (operator setting,
  default 2). Builds over the limit are not created yet; due Packages queue
  in dependency order, oldest first. Without a limit, a new host's first
  report would create a Job for every package at once. The scheduler would
  then fill every node, or leave most pods `Pending` with no order between
  them.
- Failed builds retry with backoff (default: 3 tries per upstream state).
  After that the Package waits for the upstream state to change: a new
  commit or version, or for VCS packages a new `vcsRef`. A change resets the
  count. The `BuildFailed` message names the state that failed. The waits are
  5 minutes after the first failure and 4 times longer after each later one.
  Each PackageBuild carries its try number in the annotation
  `aur-operator.bo0tzz.me/attempt`; retention keeps the newest failed build,
  so the count survives.
- Changing the profile's `resources` also ends that wait: the next build is
  try 1 again, at once. Each
  PackageBuild records the resources it was created with in
  `spec.resources`, and a failed build holds its Package back only while the
  profile's resources equal them. A failed build without them (from before
  v0.3.0) doesn't hold it back either.
- **Who writes what.** The controller applies `Package.spec` (without
  `review`) with server-side apply. Status is shared: the controller writes
  `wantedBy`, `unwantedSince`, `pkgnames`, `dependsOn`, `upstream`, `aur`, `staleNeeds`,
  `lastBuild` and the `Ready`, `Building`, `BuildFailed` and `Blocked`
  conditions; the publisher writes `published` and `ArtifactMissing`. Each
  reads the object and replaces its status guarded by `resourceVersion`, so
  neither overwrites the other's fields.

**Failures must be visible**, not only retried. A failing Package shows up in
four places:

1. the Package's `BuildFailed` condition, with the last build's message and
   log URL;
2. a Kubernetes Event on the Package;
3. a metric, `aur_operator_package_failing{package,profile} 1`, for alerting
   in the cluster's monitoring;
4. the hook's output on every host that uses the package, through the report
   response (see [Transport](#transport)). You see it on your next
   `pacman -Syu`.

Notifications (ntfy, mail) are a separate item.

### PackageBuild (created by the controller, one per build)

Name: `{package}.{n}`. The owning Package is its ownerReference, so it is
deleted along with it. It runs as exactly one Job.

**Retention.** The controller keeps at most two PackageBuilds per Package:
the newest one, and the newest failed one if that is older. Everything
older is deleted. The history lives in the publisher's logs, not in etcd.
So a host with 100 AUR packages has between 100 and 200 PackageBuilds, and
in steady state about 100. Jobs get `ttlSecondsAfterFinished: 3600`, since
the log is uploaded and the PackageBuild holds the result.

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
  vcsRef: ""                  # VCS packages: Package.status.upstream.vcsRef when created
  pkgnames: [paru, paru-debug]   # the only package names the publisher accepts
  reason: update              # new | update | vcs | retry | manual | rebuild
  pkgrel: ""                  # replaces the PKGBUILD's pkgrel, for a rebuild; unset otherwise
  staleNeeds: []              # Package.status.staleNeeds when created
  rebuildRequest: ""          # the Package's rebuild annotation when created
  resources:                  # the profile's resources when created; the Job runs with these
    requests: {cpu: "1", memory: 8Gi}
    limits: {cpu: "4", memory: 8Gi}
status:
  phase: Running              # Pending | Running | Succeeded | Failed
  job: znver4.paru.7
  startedAt: "..."
  finishedAt: null
  artifacts: []               # set by the publisher; same shape as Package.status.published.artifacts
  logURL: /api/v1/builds/znver4.paru.7/log
  message: ""
  conditions: []              # PodScheduled, mirrored from the build pod
```

`phase` becomes `Succeeded` only after the publisher has published the
artifacts. A Job that exits 0 without a successful `finish` call counts as
`Failed`. The controller sets `Running` once the build pod is scheduled
(before it can upload), and `Failed` when the Job fails, times out or
disappears, or when the Job completes and the publisher hasn't recorded
`finish` a minute later. A Job the API server refuses (admission,
validation) fails the build with the server's message. One refused for a full
quota is retried without spending a try.

An OOM-killed build is retried like any other failure. Its message names
the container's memory limit (`exit code 137 (OOMKilled): its memory limit
is 8Gi`), since the build's log is lost with the container: the
builder uploads it at the end.

The build's Job gets the build's `spec.resources`, so the record is what
the build ran with even when the profile changed while the build waited for
its Job.

### The Job

Kubernetes retries a failed Job pod on its own: `backoffLimit` defaults to 6.
The controller owns retries and their backoff, so it turns that off, except
when the pod was evicted rather than failing:

```yaml
spec:
  backoffLimit: 0
  podFailurePolicy:
    rules:
      - action: Ignore        # node drain or preemption: rerun, not counted
        onPodConditions: [{type: DisruptionTarget}]
  activeDeadlineSeconds: 10800   # the profile's timeout
  ttlSecondsAfterFinished: 3600
  template:
    spec:
      restartPolicy: Never
      hostUsers: false
      serviceAccountName: aur-operator-builder   # no RBAC permissions
      automountServiceAccountToken: false        # no API token...
      volumes:
        - name: upload-token                     # ...only the publisher token
          projected:
            defaultMode: 0400                    # root only: the build user can't read it
            sources:
              - serviceAccountToken:
                  audience: aur-operator-publisher
                  expirationSeconds: 3600
                  path: token
```

`hostUsers: false` needs volumes that support idmapped mounts. NFS doesn't.
The cache volume's storage class must support them
(see [The shared caches](#the-shared-caches)).

So a Job can still run more than one pod, after an eviction. The publisher
accepts uploads only from the Job's newest pod (see [Auth](#auth)) and
discards anything an earlier pod uploaded.

The pod's `/config` is a projected volume of two ConfigMaps. The controller
writes `aur-operator-profile-{profile}` for each BuildProfile: `pacman.conf`
(`core`, `extra`, `multilib` on x86_64 profiles only, then `[aur-operator]` with `Server =
{publisher}/pacman/repo/{profile}/$arch`) and `makepkg.conf` (the profile's
`makepkgConf`). The publisher writes `aur-operator-repo-key` with the repo's
public key as `key.asc`, mounted as `/config/keys/aur-operator.asc`.
`BUILD_UPLOAD_URL` is `{publisher}/api/v1/builds/{build}`, where
`{publisher}` is the publisher's in-cluster URL. When the build's resources have a CPU
limit, `BUILD_JOBS` comes from the downward API: the build container's
`limits.cpu` with divisor 1, which rounds up to whole CPUs. Without a CPU
limit it isn't set, since the downward API would give the node's CPUs. With a cache PVC set, the
Job mounts its `srcdest/{pkgbase}` and `ccache/{profile}/{pkgbase}`
subPaths. The Job's name is the build's, or a prefix of it with a hash when
the name is longer than a label value (63 characters).

## 3. Builder image

The builder image builds one pkgbase at one commit, for one profile. It knows
nothing about the CRDs. Its environment is what devtools gives a build: Arch's
`multilib-devel` image (so `base-devel` and the 32-bit toolchain), the
`en_US.UTF-8` and `de_DE.UTF-8` locales, and a machine ID made at start.
Everything it needs comes from env vars and files, so these two do the same
thing:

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
| `BUILD_UPLOAD_TOKEN_FILE` | with upload | file holding the upload token, readable by root only (so the pod sets no `fsGroup`). The builder refuses to start if the build user can read it. In the cluster this is a projected service account token (see [Auth](#auth)), re-read before each request because kubelet rotates it |
| `BUILD_PKGREL` | no | the `pkgrel` the packages get instead of the PKGBUILD's, `integer[.integer]` |
| `BUILD_JOBS` | no | how many parallel jobs the build runs; in the cluster, the container's CPU limit. Unset or not a positive number: the build tools keep their own defaults |
| `/config/pacman.conf` | in the cluster | pacman config. Without it (a local run) the image's default is used, with only the official repos. It lists the aur-operator repo for this profile, so AUR dependencies install as normal repo packages. The repo's key is trusted through `/config/keys/` |
| `/config/keys/*.asc` | no | public keys to add and locally sign in the build pod's keyring |
| `/config/makepkg.conf` | no | appended to the image's default `makepkg.conf` (the profile's `makepkgConf`). The image turns off `-debug` packages; `OPTIONS+=(debug)` here turns them back on |
| `/cache/srcdest` | no | if mounted, used as `SRCDEST`. The controller mounts only this pkgbase's directory |
| `/cache/ccache` | no | if mounted, ccache/sccache directory, and `ccache` is enabled in `BUILDENV`. The controller mounts only this pkgbase's and profile's directory |
| `/out` | no | artifacts are also written here, for local runs |
| `TRACEPARENT` | no | the W3C trace context the build's spans go under (see [Traces](#traces)) |
| `OTEL_EXPORTER_OTLP_*` | no | where the spans go; without an endpoint, none are exported |

With `BUILD_JOBS` set, the builder creates a GNU make jobserver with `{N}`
slots, a fifo at `/build/jobserver`, and passes it to makepkg in its
environment as `MAKEFLAGS=-j{N} --jobserver-auth=fifo:/build/jobserver`.
make, ninja, cargo and GCC's `-flto=auto` all take their jobs from it, so
a make that runs ninja, or a link that runs LTO jobs, shares the `{N}`
slots rather than starting its own. As in make's protocol, each tool the
PKGBUILD starts itself runs one job without a token, so tools it runs in
parallel can go past `{N}` by one each. ninja reads no count from the
environment, so once ninja is installed the image's `ninja` wrapper goes
first in `PATH`. It joins the jobserver, or passes `-j{N}` when there is
none (when the profile sets its own `MAKEFLAGS`, or make runs it with a
pipe jobserver, which ninja can't join). The builder also sets
`BUILD_JOBS={N}`, `CARGO_BUILD_JOBS={N}`, `GOMAXPROCS={N}` (go build's
`-p`), `JOBS={N}` (node-gyp, waf), `SCONSFLAGS=-j{N}` and `MAX_JOBS={N}`
(PyTorch extensions). The image's `makepkg.conf` replaces zstd's `-T0`
with `-T{N}`. makepkg reads `makepkg.conf` after its environment, so a
`MAKEFLAGS` in the profile's `makepkgConf` wins, and replaces the
jobserver along with the count: the profile then takes over job control,
and GCC's `-flto=auto` only shares make's own jobserver. These are
defaults: a count on a tool's
command line in the PKGBUILD (`make -j$(nproc)`, `cargo build -j8`,
`ninja -j20`) overrides them.

### What it does

1. As the `builder` user: clone `BUILD_SOURCE_URL`, check out
   `BUILD_SOURCE_COMMIT`, change to `BUILD_SOURCE_PATH`.
2. As root: install `depends`, `makedepends` and `checkdepends` from
   `.SRCINFO` with libalpm, in one full-upgrade transaction (like `pacman -Syu
   --needed`), using `/config/pacman.conf`. Without a committed
   `.SRCINFO`, the builder first generates it with `makepkg --printsrcinfo`
   as the `builder` user, which sources the PKGBUILD.
3. As the build user, import the keys in `validpgpkeys`, from
   `keys/pgp/{fingerprint}.asc` in the repository (the AUR convention) or
   else from a keyserver, so makepkg can verify signed sources.
4. As the unprivileged `builder` user (no capabilities, and `no_new_privs`
   so it can't gain any), run `makepkg --noconfirm`. There is no `-s`, because the
   dependencies are already installed. With `BUILD_PKGREL` set, it runs
   `makepkg --nobuild` first, then appends `pkgrel={BUILD_PKGREL}` to the
   PKGBUILD as the build user, then runs `makepkg --noextract`: makepkg
   resets `pkgrel` to 1 when `pkgver()` changes the version. Apart from the `.SRCINFO` step, the
   PKGBUILD runs only here, and never as root. When makepkg exits, every
   process of the `builder` user is killed.
   makepkg runs in a login shell, as devtools runs it, so the
   `/etc/profile.d` scripts of installed packages set up the build's
   environment (perl's `core_perl` tools, a JDK's `bin` on `PATH`).
5. Upload the result (below). Root copies the packages with the build
   user's read access into a root-only directory and uploads from there, so
   a symlink the build leaves behind can't make root read another file.

It never signs anything. Its only credential is its upload token.

**Trust boundary.** In step 2, the install scriptlets and alpm hooks of AUR
dependencies (packages we built ourselves) run as root in the pod. That's
deliberate, and suppressing them would add nothing. A build already trusts
its dependencies completely: it links against their libraries and runs their
binaries as the build user. So a malicious dependency can taint the dependent
package's output whether or not its scriptlet runs. Root in the pod can reach
no more than that: it is confined by the user namespace, and the pod's only
credential is an upload identity for this one build, whose output the
publisher checks (see [Publisher](#4-publisher)). Two things keep a bad
package from spreading further: the review gate (a separate item), and the
publisher's check that a build can only publish its own pkgnames.

**Why one container and not a root init container.** An init container can't
install the dependencies for the build container: each container has its own
root filesystem, and pacman installs to `/usr`. Instead, the pod runs with
`hostUsers: false`, a pod user namespace. That is on by default since
Kubernetes 1.33 and GA in 1.36. Root in the pod then maps to an unprivileged
UID on the node, so the short root step has no power outside the pod. The pod
is never privileged, and a fresh pod is the clean chroot, so no
`makechrootpkg` is needed.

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

Each request carries `traceparent` when the build runs under one.

The log is uploaded even when the build fails, and `finish` is sent with
`"result": "failed"`. If the log upload fails, `finish` says `failed` too, so
no build is published without its log.

## 4. Publisher

The publisher receives builds, checks them, signs them, and serves the repo.

- **It authenticates the pod**, not a shared secret (see [Auth](#auth)), and
  accepts uploads for a build only while the build is `Running`. Uploads are
  staged per pod, and `finish` publishes them.
- **It checks before it signs.** On `finish` with `succeeded`, each file must
  be a package whose `.PKGINFO` has a `pkgname` from the build's `pkgnames`,
  `pkgbase` equal to the build's `pkgbase`, `arch` equal to the build's arch
  or `any`, and the expected version: the build's `version`, with its
  `pkgrel` in place of the release when it has one. Without this check, a malicious
  PKGBUILD could upload a package named `glibc` and have it signed. VCS
  packages (`-git` and the like) set their version in `pkgver()` at build
  time, so for them the version only has to be newer than the published one.
  A package is VCS when its pkgbase ends in one of paru's default devel
  suffixes (`-git`, `-cvs`, `-svn`, `-bzr`, `-darcs`, `-always`, `-hg`,
  `-fossil`). For these, `published.version` is the version that was built,
  not the one in `.SRCINFO`, so the controller decides whether a VCS build is
  due by `commit` and `vcsRef`, not by version.
- **It names the files itself.** The upload's filename is ignored. The
  publisher names each file
  `{pkgname}-{epoch:pkgver-pkgrel}-{arch}.pkg.tar.zst` from the checked
  `.PKGINFO`. If a file with that name already exists with a different
  digest, it rejects the build instead of overwriting the file. The repo
  database and the artifact records use only these names. So no upload can
  replace another package's file at an existing URL.
- **Signing and repo-add.** It writes a detached signature for each package,
  then adds all of a build's packages with one `repo-add --sign` (no
  `--remove`: that would delete the old file, which pruning keeps), so the
  repo never shows half a build. The repo database is signed too.
- **Serving.** It serves `/pacman/repo/{profile}/{arch}/` as static files: the
  `aur-operator.db`/`.files` databases and their `.sig`, plus the packages and
  their `.sig`. The public key is at `/pacman/repo/key.asc`. It is also in the
  ConfigMap `aur-operator-repo-key` (key `key.asc`), which the controller
  mounts into builder pods at `/config/keys/`. Clients import it with
  `pacman-key --add` and `pacman-key --lsign-key`.
- **The signing key.** On first start the publisher generates an ed25519 key
  without a passphrase into the Secret `aur-operator-signing-key` (key
  `signing-key.asc`). A Secret created before that start, with exactly one
  such key, is used instead. The Secret is the only copy. If it is lost while
  the volume holds a signed repo, the publisher refuses to start. Then
  restore the Secret. Or scale the publisher to zero, delete `/data/repo`, and
  scale it back up, so that the publisher makes a new
  key and every package is built again. Each host must then import the new
  key. The key can't be rotated in place, because builders trust only the
  current key.
- **Pruning.** It keeps the current and the previous file of each package, so
  a host that has not refreshed its database yet can still download. The
  previous file is the one the last publication listed, even when it is not
  the newest by version. The previous publication's files are recorded in
  `published.previousFiles`. Older
  files and their `.sig` are deleted after each publish, separately from
  `repo-add`.
- **Deleted Packages.** Before it adds a build's files to the repo, it puts
  the finalizer `aur-operator.bo0tzz.me/publisher` on the Package, and it
  rejects builds of a Package that is being deleted. Every minute it looks
  for deleted Packages with that finalizer. For each database of the
  Package's profile, it runs one `repo-remove --sign` with the pkgnames the
  database lists under the Package's pkgbase, so a split package that a
  later build left out goes too. It then deletes every package file whose
  `.PKGINFO` has that pkgbase, signature first, except files another
  Package publishes. A file stays served until the database no longer
  lists it, and a pass that stops halfway still finds the files by their
  pkgbase. Last, it removes the finalizer, so the deletion completes. The
  same pass adds
  the finalizer to a published Package that lacks it. Because the
  finalizer holds the deletion, a publisher that was down catches up when
  it starts. This holds the Lease, like `finish`.
- **Logs.** It keeps build logs at `/api/v1/builds/{build}/log`: the last 10
  per Package, including those of deleted PackageBuilds.
- It records the result in the PackageBuild's status (`artifacts`, `phase`)
  and the Package's `published`. The Package goes first, so a build shown as
  `Succeeded` is always published. `published.vcsRef`, `pkgrel`,
  `staleNeeds` and `rebuildRequest` come from the build's spec, and `needs`
  and `provides` from the files (see "Rebuilds" under Package). A rejected build gets `phase: Failed` with the reason in
  `message`, and `finish` answers `422`. A failure while publishing (signing,
  `repo-add`) answers `500` and also fails the build. Files a failed publish
  moved into the repo are removed again, so a retry is not refused as an
  overwrite. `finish` runs one at a time, across replicas, and checks the pod and the build
  again once it has the lock. It then moves the pod's uploads out of
  `staging/`, so a later upload can't change them between the checks and
  the signature. A build's result is written only while it is `Running`.
  A `finish` retried after the Package was written but the build was not
  only completes the build.

### Artifacts and storage

This follows Flux's source-controller. A controller owns a store, serves it
over HTTP, and puts each artifact's URL and digest in the status of the
object that produced it. Consumers fetch by URL, and the cluster state says
what exists.

- **The store is a PersistentVolume owned by the publisher**, mounted
  read-write only in its pods. With more than one replica it must be
  `ReadWriteMany`: every replica serves the repo and logs, and takes
  uploads. `finish`, the audit, dropping deleted Packages and the creation of empty databases hold the
  Lease `aur-operator-publisher` while they run, so only one replica writes
  the repo at a time. Before each file it links, signs or deletes, and
  before `repo-add`, a replica checks that its last renewal is still within
  the Lease (less a margin). If that fails before `repo-add`, `finish`
  answers `503` and the build retries; in pruning, or in undoing a failed
  publish, the replica just stops deleting; the audit logs an error for
  that Package and goes on to the next. A replica that can't renew in
  time exits, which ends any `gpg` or `repo-add` it started: the publisher
  is the container's PID 1.
  This relies on timing, like any Lease. A replica that stalls after a
  check can still finish that one step, such as a `repo-add` already
  running, after another replica took over. Files linked into the repo by
  a publish that stopped before `repo-add` (a crash, or a lost Lease) stay
  there, unlisted, until a retry of the same build reuses them or the
  audit deletes them.
  The store:

  ```
  /data/repo/{profile}/{arch}/   aur-operator.db, .files, packages, .sig files
  /data/logs/{package}/{build}.log
  /data/staging/{build}/{pod}/   uploads before finish
  /data/publishing/{build}/{pod}/ uploads while finish checks them
  ```

  The `repo/` tree is the pacman repo, served as static files. pacman needs
  nothing else.
- **Artifact records** carry `file`, `url`, `digest` (`sha256:`) and `size`,
  like Flux's `Artifact`. They are in `PackageBuild.status.artifacts` and
  `Package.status.published.artifacts`. The URL is relative to the
  publisher's public base URL.
- **The disk is the source of truth for the repo, not the CRDs.** At
  startup, and every hour, the publisher checks each Package's
  `status.published.artifacts` against the disk: that each file exists with
  its recorded size. Content is hashed once, at publish; after that, pacman
  verifies each package's signature on download, so a corrupted file fails
  on the host instead of installing. For a Package with a missing file or
  one of another size, it clears `status.published` and sets an
  `ArtifactMissing` condition. The upstream state then differs from the
  empty published state, so a build becomes due under the normal rule. All
  of that publication's files are then deleted, so the rebuild can publish
  every package of the pkgbase again under the same names. The same pass removes the uploads, staged or
  taken by `finish`, of builds that are gone or no longer `Running`, which
  will never call `finish`. A `Running` build's taken uploads stay, so a
  `finish` interrupted by a restart can be retried. Last, it deletes each
  package file and `.sig` in a repo directory that its database doesn't
  list and no Package's `published` names, in `artifacts` or in
  `previousFiles`. For a publication recorded
  before `previousFiles` existed, it also keeps the files of its pkgnames
  that are older than its artifacts (if that publication was a downgrade,
  the newer file pruning kept goes). Otherwise a file left by an
  interrupted publish would make every rebuild of that version with other
  bytes fail as an overwrite. A directory without a database is left
  alone; but after a lost database, the creation of empty databases runs
  first, so the sweep then keeps only what Packages name. A retried
  `finish` links its files again from its taken uploads.
  After a lost PVC, the publisher first
  creates empty repo databases, and everything is rebuilt in dependency
  order.
- **Object storage** (S3) can be added as a second backend later: the
  publisher would answer package downloads with a redirect, as the pin
  proxy will. Nothing in the contracts changes. A single PVC is enough for
  one person: the repo holds two versions of each package.

## Auth

| From → to | How |
|---|---|
| Host reporter → intake | A token of the Host's own ServiceAccount, which has no RoleBindings, for the audience `aur-operator-intake`, so the API server refuses it. Intake checks it with a `TokenReview` and binds it to the Host that owns the ServiceAccount; deleting the Host or the ServiceAccount revokes it |
| Host pacman → repo | None needed for reads: packages and databases are signed. Put it behind your ingress auth if you like; pacman supports `https://user:pass@…` in `Server` |
| Builder pod → publisher | A projected service account token, audience `aur-operator-publisher`, valid 1 hour, bound to the pod. The publisher sends it in a `TokenReview` with `spec.audiences: [aur-operator-publisher]` (without that, the API server checks for its own audience and rejects the token). It accepts only `status.authenticated: true` with `aur-operator-publisher` in `status.audiences`. The response names the pod (`authentication.kubernetes.io/pod-name` and `pod-uid` in `user.extra`). The publisher looks up the pod and follows its ownerReference to the Job and the PackageBuild. The pod must be the Job's newest pod and the build must be `Running`. No secret is minted or stored, and the token dies with the pod |
| Controller, publisher → Kubernetes API | Their own service account with RBAC: the CRDs, Jobs, Pods (read), Events, and `tokenreviews` create. The controller also creates the Hosts' ServiceAccounts, their tokens (`serviceaccounts/token` create) and the token Secrets (create and patch, no read). The publisher also needs `leases` create, and get and update on `aur-operator-publisher`, and `secrets` create, and get on `aur-operator-signing-key`: it keeps its signing key there and generates it on first start, unless `PUBLISHER_SIGNING_KEY` names a key file |
| Builder pod → Kubernetes API | None: `automountServiceAccountToken: false`, and the builder service account has no RBAC |
| Controller ↔ publisher | No direct calls: the controller writes PackageBuilds and Jobs, the publisher writes `published` status, both through the Kubernetes API. Builds reach the publisher with the builder pod's token above |

For a local `podman run` there is no upload, or an operator-issued token for
debugging.

### The shared caches

A shared ccache or source cache would let one malicious PKGBUILD poison
another package's build: it could plant object files or tarballs that a
later build trusts. To prevent that:

- The cache volume holds one directory per pkgbase, and a Job mounts only
  its own with `subPath`. A build can only poison its own later builds,
  which run the same PKGBUILD anyway.
- `SRCDEST` holds only downloads that makepkg checks against the PKGBUILD's
  checksums, except VCS sources and `SKIP` checksums. The per-pkgbase
  directory covers those.
- ccache is also split per profile, since the flags differ.
- Caches are disposable. Deleting a directory only costs a slower build.

`subPath` mounts of one `ReadWriteMany` volume need RWX storage. With only
`ReadWriteOnce`, the controller can instead pin builds to the cache's node.

Which one is up to the deployment. The storage class
must support idmapped mounts for `hostUsers: false`, which NFS doesn't.

The builder `chown`s the top of `/cache/srcdest` and `/cache/ccache` to its
build user (UID 1000 in the pod) at start, so a new directory needs no setup.
Build pods don't use `fsGroup` for that. With `fsGroup` set, kubelet makes
the projected upload token group-readable (`0640`) for that group, and the
PKGBUILD could read it.

## Observability

### Metrics

The controller and the publisher serve `/metrics` in Prometheus' text format
on port 9090, named `metrics` in their Services. Every name starts with
`aur_operator_`. Only the Lease holder runs the controller's loops, so the
other replicas export no loop, build, package or host series. Aggregate with
`max` or `sum` across pods.

Controller:

| Metric | Labels | What |
|---|---|---|
| `package_failing` | `package`, `profile` | 1 while the Package's `BuildFailed` is `True` |
| `package_published_timestamp_seconds` | `package`, `profile` | `status.published.at` |
| `packages` | `profile` | Packages |
| `packages_published` | `profile` | Packages with something published |
| `published_bytes` | `profile` | size of the published files |
| `builds` | `profile`, `phase` | unfinished PackageBuilds: `pending` or `running` |
| `builds_queued` | `profile` | due Packages waiting for a build slot |
| `max_concurrent_builds` | | the limit |
| `builds_finished_total` | `profile`, `result` | builds that ended: `succeeded` or `failed` |
| `build_duration_seconds` | `profile`, `result` | histogram, `startedAt` to `finishedAt` |
| `last_build_finished_timestamp_seconds` | | the newest `finishedAt` of any PackageBuild |
| `loop_runs_total` | `loop`, `result` | runs of the `planner` and `reconciler`: `ok` or `error` |
| `loop_duration_seconds` | `loop` | histogram |
| `loop_last_success_timestamp_seconds` | `loop` | the last run without an error |
| `loop_started_timestamp_seconds` | `loop` | when this replica took the Lease and started the loops |
| `aur_rpc_requests_total` | `kind`, `result` | `info` or `search`; `ok`, `rate_limited` or `error` |
| `aur_rpc_request_duration_seconds` | `kind` | histogram |
| `aur_archive_fetches_total` | `result` | `downloaded`, `not_modified` or `error` |
| `aur_archive_fetch_duration_seconds` | `result` | histogram |
| `reports_total` | `host`, `result` | reports intake answered: `accepted`, `rejected`, `unauthorized` or `error` |
| `host_created_timestamp_seconds` | `host` | the Host's creation |
| `host_last_report_timestamp_seconds` | `host` | the Host's `status.lastReportAt` |
| `host_packages` | `host` | the Host's `status.packages` |

A planner run is an error when any profile failed to plan. A reconciler run
is an error when any API call on an object failed, other than the conflicts
and quota waits it expects.

`reports_total` carries the host only once its token matched, so a client
can't make up label values. An `unauthorized` report has `host=""`. A build
is counted when the controller first sees it finished. Builds that finished
before the Lease holder's first pass aren't counted, so a failover counts
none twice.

Publisher (`aur_operator_publisher_`):

| Metric | Labels | What |
|---|---|---|
| `finishes_total` | `profile`, `result` | `finish` calls: `published`, `failed` (the build failed), `rejected`, `error`, or `retry` (authorization or the Lease, the builder retries) |
| `step_duration_seconds` | `step` | histogram of `check`, `sign` and `repo_add` |
| `step_failures_total` | `step` | |
| `requests_total` | `route`, `method`, `code` | the builders' API: `file`, `log` and `finish` |
| `request_duration_seconds` | `route`, `method` | histogram; for `file`, the upload |

Per-package labels appear only on `package_failing` and
`package_published_timestamp_seconds`. Everything else is per profile or
host, which an admin creates.

### Scraping and alerts

The chart's `metrics` values turn on a `ServiceMonitor`
(prometheus-operator, and VictoriaMetrics' operator converts it by default),
a `VMServiceScrape` for VictoriaMetrics with that conversion off, and a
`PrometheusRule` (vmalert reads it after conversion). All are off by default.
The alerts are plain PromQL, so they run on Prometheus and VictoriaMetrics.
They match on the `namespace` label that both operators add.

| Alert | Fires when |
|---|---|
| `AurOperatorPackageFailing` | a Package has been failing for an hour. That covers the default retries. |
| `AurOperatorHostSilent` | a Host hasn't reported for `hostSilentDays` (default 7), counted from its creation if it never has |
| `AurOperatorPlannerFailing` | for an hour, every planner run in the hour before failed, or none succeeded (or, before the first, started) in 30 minutes |
| `AurOperatorAurUnreachable` | for an hour, every AUR RPC request in the hour before failed: one to two hours into an outage |
| `AurOperatorBuildsStuck` | for an hour, builds were queued or pending and no PackageBuild had finished in the 3 hours before |

### Traces

With `OTEL_EXPORTER_OTLP_ENDPOINT` (or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`)
set, the controller, the publisher and the builds export spans over
OTLP/HTTP with protobuf. Unset, they export nothing. The other standard
`OTEL_*` variables apply too: `OTEL_SERVICE_NAME` (default
`aur-operator-controller`, `aur-operator-publisher` and
`aur-operator-builder`), `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_TRACES_SAMPLER`
and the exporter's headers and timeout. `OTEL_SDK_DISABLED=true` or
`OTEL_TRACES_EXPORTER=none` turns export off. The chart's
`telemetry.otlpEndpoint` sets the endpoint on both Deployments.

One package update is one trace, or one branch of its report's trace when
a report brought the package in. The steps hand the trace on as a W3C
`traceparent`: in HTTP headers, in the annotation
`aur-operator.bo0tzz.me/traceparent` on the objects, and in the build pod's
environment.

| Span | Where | Parent | Hands on through |
|---|---|---|---|
| `PUT /pacman/reports/{host}` | intake | the report's `traceparent` header, if any | the PackageSet's annotation, when the report changed it |
| `plan` | planner, one per round | none; links to the reports that changed since the round before | |
| `package.update` | planner, when a Package is new or its upstream commit or VCS ref changed | for a new Package, the report that wants it (directly or through the Packages that need it); otherwise none. Links to its `plan` | the Package's annotation |
| `build.schedule` | reconciler, creating a PackageBuild | `package.update` for a `new`, `update` or `vcs` build; for a `rebuild` or `manual` one none, with a link to it; for a `retry`, the try before it | the PackageBuild's annotation |
| `build.job` | reconciler, creating the Job | `build.schedule` | `TRACEPARENT` in the Job's environment |
| `build` | builder, the whole run | `TRACEPARENT` | |
| one span per stage, e.g. `building` | builder | `build` | `traceparent` on the uploads, `finish` and the log |
| `PUT`/`POST /api/v1/builds/...` | publisher | the request's `traceparent` | |
| `publish` | publisher, `finish` | the request | |
| `check`, `sign`, `repo_add` | publisher | `publish` | |

The CRD hop uses parent and child within one update, and links where one
loop serves many. A planning round or a reconciler pass covers any number of
updates and runs on a timer, so it can't be the parent of each, and as a
root it would hold days of unrelated builds in one trace. So the update's
own span (`package.update`) is the root that the rest hangs from, and it
links to the round that found it. A report that adds packages starts the
trace one step earlier, so the trace runs from the report to the publish,
with one `package.update` branch per package the report brought in.
The reconciler has no span of its own: it runs every few seconds, and
`build.schedule` and `build.job` carry what it does to a build. A retry
stays in the update's trace; a rebuild for a stale library or on request
starts its own and links to the update.

Spans carry the object names as attributes: `package`, `build`, `job`,
`reason` and `attempt`, and on `package.update` the upstream `commit` and
`version`. The controller passes the exporter's endpoint, protocol and
timeout to build Jobs, but not `OTEL_EXPORTER_OTLP_HEADERS`: those can hold
credentials, and a build runs untrusted code. A collector that needs
credentials has to take the builds' spans without them, or drop them. The
builder doesn't pass `OTEL_*` or `TRACEPARENT` on to makepkg.

### Logs

`LOG_FORMAT=json` (the chart's `telemetry.logFormat`) writes one JSON object
per line instead of text, with the fields of the event and its span at the
top level, `message` among them. When traces are exported, a line logged
inside a span carries its trace and span IDs (`openTelemetry.traceId` and
`openTelemetry.spanId`), so a log view can link to the trace. `RUST_LOG`
sets the level, as before; only spans at that level or above are exported.

### Dashboards

Two Grafana dashboards are in `charts/aur-operator/dashboards/`, as plain
dashboard JSON:

- `aur-operator` (`aur-operator-overview`): builds, build slots and
  durations, every published or failing package with its state and when it
  was last published, hosts and their reports, the repository's size, the
  controller's loops and AUR requests, and the publisher. A package links
  to its dashboard; the package picker also takes a name typed in, for a
  package that is neither yet.
- `aur-operator: package` (`aur-operator-package`): one package's build
  state and last publish, its profile's builds, and its traces and logs.

Datasources are template variables, never fixed UIDs, and the queries are
PromQL, so the dashboards run on Prometheus and VictoriaMetrics with only
the datasources picked. Traces and logs need a query language per backend,
so the package dashboard has a collapsed row for each pair, with its own
datasource variables:

| Row | Traces | Logs |
|---|---|---|
| VictoriaTraces and VictoriaLogs | a `jaeger` datasource, e.g. VictoriaTraces' `/select/jaeger` | the VictoriaLogs plugin, with the fields the victoria-logs-single chart's Vector writes (`kubernetes.pod_namespace`, `kubernetes.pod_name`, `log.package`) |
| Tempo and Loki | a `tempo` datasource (VictoriaTraces' `/select/tempo` works too) | `loki`, with `namespace` and `pod` labels |

The traces are those with a span whose `package` attribute is the package,
from the service `aur-operator-controller` (the hidden `service` variable).
The logs are the controller's and publisher's JSON lines with that
`package` field, and the output of the package's build pods, named
`{package}.{n}-{suffix}`. A build whose name is over 63 characters has a
shortened Job name, and its pods' output isn't matched.

The chart's `dashboards` values ship them as a `GrafanaDashboard` per
dashboard (grafana-operator) or one ConfigMap with the `grafana_dashboard`
label for Grafana's sidecar. Both are off by default. Importing the JSON by
hand works too.

## Repository layout

```
crates/
  api/          CRD types (kube-rs derive), report format parser and printer
  operator/     the aur-operator binary: intake, controller, publisher
  reporter/     aur-operator-report, the client binary
  builder/      aur-operator-build, the builder image's entrypoint
  telemetry/    OTLP trace export and W3C trace context, for the operator and the builder
images/
  builder/      the builder image (Containerfile, tests)
  operator/     the aur-operator image (Arch-based: the controller links libalpm)
packaging/
  reporter/     PKGBUILD for the reporter and the pacman hook
charts/
  aur-operator/ the Helm chart: CRDs, controller, publisher, default profile
docs/
```

The CRD YAML in `charts/aur-operator/crds/` is generated from `crates/api`,
so the Rust types are the source of truth for the schema. This document is
the source of truth for what the fields mean.

Helm installs `crds/` but never upgrades it, so after a schema change apply
them by hand before `helm upgrade`:
`kubectl apply --server-side -f charts/aur-operator/crds/`.

## Out of scope for the MVP

These are tracked as separate work items:

- Rebuilding a published version for a new commit with the same version,
  or for a change of the profile's `makepkgConf`. The rebuild annotation
  covers both by hand.
- The snapshot pin proxy for the official repos.
- The review gate: what it guards against, and who sets
  `Package.spec.review`.
- Starting the server build at first install (paru `PreBuildCommand`).
- Build log streaming and notifications.
- A web dashboard. Kubernetes tools (k9s, Headlamp) already show the CRDs,
  and the hook shows failures where you'll see them. A page from the
  publisher listing hosts, packages, failing builds and logs could come with
  the notifications work, once it's clear what is missing.
- `aarch64` profiles on an Arch Linux ARM builder image.
