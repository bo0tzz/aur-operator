# Deploying aur-operator

Everything runs in the namespace `aur-operator`. The publisher's route is an
`HTTPRoute`, so the cluster needs the Gateway API CRDs and a Gateway with an
HTTPS listener (with TLS) for the repo's hostname. Hosts send their report
token to that hostname, so it must be HTTPS. If the Gateway has more than one
listener, select the HTTPS one with `sectionName` in the route's
`parentRefs`. If the Gateway is in another namespace, its listener's
`allowedRoutes.namespaces` must admit `aur-operator`.

1. Create a kustomize overlay of `deploy/publisher` for your cluster (see
   below).
2. Apply everything:

   ```sh
   kubectl create namespace aur-operator
   kubectl apply -f deploy/crds
   kubectl apply -k deploy/profiles
   kubectl apply -k deploy/controller
   kubectl apply -k path/to/your/publisher-overlay
   ```

## Publisher

The publisher signs builds and serves the pacman repo.

### Signing key

The publisher creates its own signing key. On its first start it generates
an ed25519 key without a passphrase and stores it in the Secret
`aur-operator-signing-key`. After that it reads the key from that Secret.
The publisher serves the public key at `/repo/key.asc`. `/setup` shows its
fingerprint and the commands that add it to pacman's keyring.

The Secret is the only copy of the key. Include it in your cluster backups.
If the Secret is lost but the volume still holds a signed repo, the
publisher does not start. Then do one of these:

- Restore the Secret.
- Delete `/data/repo` on the volume. The publisher then generates a new key,
  and every package is built again. Each host must run the `pacman-key`
  commands from `/setup` again.

To use a key of your own, create the Secret before the first start, with
the armored secret key under `signing-key.asc`. It must hold exactly one
secret key, without a passphrase.

The key cannot be rotated in place. Builders trust only the current key, so
databases and packages signed with the old key would fail in builds.

### Your overlay

Patch these in your overlay:

- `PUBLISHER_BASE_URL` in `deployment.yaml`: the public `https://` URL of
  the repo, shown in `/setup`.
- `httproute.yaml`: `parentRefs` (with `namespace` and `sectionName` as
  needed) and the hostname. It routes `/repo` and `/setup` to the publisher
  and `/api/v1/reports` to intake, the server URL that `/setup` gives hosts.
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
reason the publisher runs as one replica with the `Recreate` strategy. It
sets no `storageClassName`, so it needs a default StorageClass that can
provision `ReadWriteOnce` volumes. Otherwise set `storageClassName` in your
overlay, or create a matching PersistentVolume.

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
