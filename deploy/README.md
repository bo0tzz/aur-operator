# Deploying aur-operator

Everything runs in the namespace `aur-operator`:

```sh
kubectl create namespace aur-operator
kubectl apply -f deploy/crds
kubectl apply -k deploy/profiles
kubectl apply -k deploy/controller
kubectl apply -k deploy/publisher
```

## Publisher

The publisher signs builds and serves the pacman repo. Before you apply
`deploy/publisher`, create its signing key and adjust the manifests for your
cluster.

### Signing key

The publisher needs one secret key without a passphrase. It imports the key
into a new keyring at every start. Generate the key on a trusted machine,
in a throwaway keyring:

```sh
export GNUPGHOME=$(mktemp -d)
gpg --batch --passphrase '' --quick-gen-key 'aur-operator <aur@example.com>' ed25519 sign never
gpg --armor --export-secret-keys > signing-key.asc
kubectl -n aur-operator create secret generic aur-operator-signing-key \
  --from-file=signing-key.asc
shred -u signing-key.asc && rm -rf "$GNUPGHOME"
```

The file must hold exactly one secret key, or the publisher does not start.
Keep a backup of the key elsewhere. If you lose it, the hosts must trust a
new key. The publisher serves the public key at `/repo/key.asc`. `/setup`
shows its fingerprint and the commands that add it to pacman's keyring.

To rotate the key, replace the Secret and restart the publisher. Every
package that is already published keeps its old signature until it is
rebuilt, so the hosts must trust both keys until that happens.

### Things to change

Use a kustomize overlay to patch these:

- `PUBLISHER_BASE_URL` in `deployment.yaml`: the public URL of the repo,
  shown in `/setup`.
- `httproute.yaml`: the Gateway in `parentRefs` and the hostname. Only
  `/repo` and `/setup` are routed. Builders upload through the Service
  `aur-operator-publisher`. The controller's default `CONTROLLER_PUBLISHER_URL`
  points at that Service.
- The size of the PVC in `pvc.yaml`. The volume holds two versions of every
  package and the largest build that is being uploaded. Some AUR packages
  are tens of GB. There is no limit on the size of one upload, so free space
  on this volume is the only limit.

The PVC is `ReadWriteOnce` and mounted only by the publisher. For that
reason the publisher runs as one replica with the `Recreate` strategy.
