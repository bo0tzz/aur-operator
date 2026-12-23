# Deploying aur-operator

Everything runs in the namespace `aur-operator`. The publisher's route is an
`HTTPRoute`, so the cluster needs the Gateway API CRDs and a Gateway with a
listener for the repo's hostname. If that Gateway is in another namespace,
its listener's `allowedRoutes.namespaces` must admit `aur-operator`.

1. Create the namespace and the publisher's signing key Secret (see below).
2. Create a kustomize overlay of `deploy/publisher` for your cluster (see
   below).
3. Apply everything:

   ```sh
   kubectl apply -f deploy/crds
   kubectl apply -k deploy/profiles
   kubectl apply -k deploy/controller
   kubectl apply -k path/to/your/publisher-overlay
   ```

## Publisher

The publisher signs builds and serves the pacman repo.

### Signing key

The publisher needs one secret key without a passphrase. It imports the key
into a new keyring at every start. Generate the key on a trusted machine, in
a private throwaway directory:

```sh
kubectl create namespace aur-operator
umask 077
dir=$(mktemp -d)
export GNUPGHOME=$dir/gnupg
mkdir "$GNUPGHOME"
gpg --batch --passphrase '' --quick-gen-key 'aur-operator <aur@example.com>' ed25519 sign never
gpg --armor --export-secret-keys > "$dir/signing-key.asc"
kubectl -n aur-operator create secret generic aur-operator-signing-key \
  --from-file=signing-key.asc="$dir/signing-key.asc"
rm -rf "$dir"
unset GNUPGHOME
```

The file must hold exactly one secret key, or the publisher does not start.
Keep a backup of the key elsewhere. The publisher serves the public key at
`/repo/key.asc`. `/setup` shows its fingerprint and the commands that add it
to pacman's keyring.

The key cannot be rotated in place. Builders trust only the current key, so
databases and packages signed with the old key would fail in builds.

### Your overlay

Patch these in your overlay:

- `PUBLISHER_BASE_URL` in `deployment.yaml`: the public URL of the repo,
  shown in `/setup`.
- `httproute.yaml`: `parentRefs` (with `namespace` if the Gateway is in
  another namespace) and the hostname. It routes `/repo` and `/setup` to the
  publisher and `/api/v1/reports` to intake, the server URL that `/setup`
  gives hosts.
  Builders upload through the Service `aur-operator-publisher`, which the
  controller's default `CONTROLLER_PUBLISHER_URL` points at.
- The size of the PVC in `pvc.yaml`. The volume holds:
  - two versions of every package;
  - the uploads of all running builds (`CONTROLLER_MAX_CONCURRENT_BUILDS`,
    default 2), staged until they are published. Some AUR packages are tens
    of GB, and there is no limit on the size of one upload;
  - the last 10 build logs of each package;
  - uploads of failed builds, until the hourly cleanup removes them.

The PVC is `ReadWriteOnce` and mounted only by the publisher. For that
reason the publisher runs as one replica with the `Recreate` strategy.

### Build logs

Build logs are not routed publicly. The log URL in a PackageBuild's status
is a path on the publisher. To read one, forward the Service in one
terminal:

```sh
kubectl -n aur-operator port-forward svc/aur-operator-publisher 8080
```

Once it says it is forwarding, in a second terminal:

```sh
build=x86-64.paru.1
curl "http://localhost:8080/api/v1/builds/$build/log"
```
