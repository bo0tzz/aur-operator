#!/usr/bin/env bash
# Tests for the builder image, run with plain podman as the contract says.
#
#   images/builder/test/run.sh [IMAGE]
#
# Builds the image unless IMAGE is given. Needs podman, git, python3, jq and
# network access (the official repos and aur.archlinux.org).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
image=${1:-}
if [[ -z $image ]]; then
	image=localhost/aur-operator-builder:test
	podman build -t "$image" -f "$here/../Containerfile" "$here/../../.."
fi

work=$(mktemp -d)
cleanup() {
	[[ -z ${server:-} ]] || kill "$server" 2>/dev/null || true
	# The container's builder user owns some of these files.
	podman unshare rm -rf "$work"
}
trap cleanup EXIT

port=18080
token=test-token-$RANDOM
printf '%s\n' "$token" >"$work/token"
# Readable only by root in the container, as in the Job.
chmod 0600 "$work/token"

fail() {
	echo "FAIL: $*" >&2
	exit 1
}

# fixture_repo NAME [PREPARE...]: the fixture as a git repo, after running
# PREPARE with its directory. Served over dumb HTTP, so the builder's shallow
# fetch by hash fails and it falls back to fetching everything.
fixture_repo() {
	local name=$1 repo=$work/git/$1.git src=$work/src/$1
	mkdir -p "$src"
	cp -R "$here/fixtures/$name/." "$src"
	[[ $# -lt 2 ]] || "${@:2}" "$src"
	git -C "$src" init --quiet
	git -C "$src" add -A
	git -C "$src" -c user.name=test -c user.email=test@example.com commit --quiet -m "$name"
	git clone --quiet --bare "$src" "$repo"
	git -C "$repo" update-server-info
	git -C "$src" rev-parse HEAD
}

# start_publisher DIR [ARGS...]: a fake publisher recording uploads into DIR.
start_publisher() {
	if [[ -n ${server:-} ]]; then
		kill "$server"
		wait "$server" 2>/dev/null || true
	fi
	mkdir -p "$1"
	python3 "$here/publisher.py" --port "$port" --git "$work/git" --out "$1" --token "$token" "${@:2}" &
	server=$!
	for _ in $(seq 50); do
		curl -s -o /dev/null "http://127.0.0.1:$port/" && return
		sleep 0.1
	done
	fail "the fake publisher didn't start"
}

# builder ARGS...: run the image. The env and mounts are the test's. The
# token is $token_file, or $work/token. A hung build fails after 15 minutes.
builder() {
	timeout 900 podman run --rm --network host \
		-v "${token_file:-$work/token}:/run/secrets/upload-token:ro" \
		"$@" "$image"
}

echo "=== hello: split package from a subdirectory, with upload, ccache, a job count and a profile"
commit=$(fixture_repo hello)
start_publisher "$work/hello"
mkdir -p "$work/cache/hello/ccache" "$work/cache/hello/srcdest" "$work/config/hello"
cat >"$work/config/hello/makepkg.conf" <<'CONF'
PKGEXT='.pkg.tar.xz'
OPTIONS+=(debug)
MAKEFLAGS="-j3"
CONF
builder \
	-e BUILD_JOBS=2 \
	-e BUILD_SOURCE_URL="http://127.0.0.1:$port/git/hello.git" \
	-e BUILD_SOURCE_COMMIT="$commit" \
	-e BUILD_SOURCE_PATH=pkg \
	-e BUILD_UPLOAD_URL="http://127.0.0.1:$port/api/v1/builds/test" \
	-e BUILD_UPLOAD_TOKEN_FILE=/run/secrets/upload-token \
	-v "$work/cache/hello/ccache:/cache/ccache" \
	-v "$work/cache/hello/srcdest:/cache/srcdest" \
	-v "$work/config/hello:/config:ro" ||
	fail "hello: the builder failed"
jq -e '.result == "succeeded"' "$work/hello/finish.json" >/dev/null ||
	fail "hello: finish says $(cat "$work/hello/finish.json")"
for pkg in aur-operator-test-1.0-1-x86_64 aur-operator-test-data-1.0-1-any aur-operator-test-debug-1.0-1-x86_64; do
	jq -e --arg f "$pkg.pkg.tar.zst" 'any(.files[]; . == $f)' "$work/hello/finish.json" >/dev/null ||
		fail "hello: $pkg missing from finish"
	[[ -f $work/hello/files/$pkg.pkg.tar.zst ]] || fail "hello: $pkg was not uploaded"
done
[[ $(jq -r '.files | sort | join(" ")' "$work/hello/finish.json") == "$(find "$work/hello/files" -type f -printf "%f\n" | sort | paste -sd" ")" ]] ||
	fail "hello: finish's files don't match the uploads"
grep -q "Starting check()" "$work/hello/log" || fail "hello: the log shows no check()"
grep -qx "jobs: MAKEFLAGS=-j3 CARGO_BUILD_JOBS=2 GOMAXPROCS=2 JOBS=2 SCONSFLAGS=-j2 MAX_JOBS=2" "$work/hello/log" ||
	fail "hello: the job count is $(grep '^jobs:' "$work/hello/log")"
grep -qx "zstd: zstd -c -T2 -" "$work/hello/log" || fail "hello: zstd threads are $(grep '^zstd:' "$work/hello/log")"
grep -qx "ninja: /usr/bin/ninja -j2 " "$work/hello/log" || fail "hello: ninja ran as $(grep '^ninja:' "$work/hello/log")"
[[ -n $(podman unshare find "$work/cache/hello/ccache" -mindepth 3 -type f ! -name stats) ]] ||
	fail "hello: ccache stored nothing: $(podman unshare find "$work/cache/hello/ccache")"
echo "ok"

echo "=== broken: a failing build still uploads its log and finishes as failed"
commit=$(fixture_repo broken)
start_publisher "$work/broken"
if builder \
	-e BUILD_SOURCE_URL="http://127.0.0.1:$port/git/broken.git" \
	-e BUILD_SOURCE_COMMIT="$commit" \
	-e BUILD_JOBS=2 \
	-e BUILD_UPLOAD_URL="http://127.0.0.1:$port/api/v1/builds/test" \
	-e BUILD_UPLOAD_TOKEN_FILE=/run/secrets/upload-token; then
	fail "broken: the builder exited 0"
fi
jq -e '.result == "failed" and .files == [] and (.message | test("building"))' \
	"$work/broken/finish.json" >/dev/null ||
	fail "broken: finish says $(cat "$work/broken/finish.json")"
grep -q 'this build fails on purpose' "$work/broken/log" || fail "broken: the log is incomplete"
grep -qx 'MAKEFLAGS=-j2 --jobserver-auth=fifo:/build/jobserver' "$work/broken/log" || fail "broken: make's job count isn't BUILD_JOBS"
grep -q '^make: .*-j2 --jobserver-auth=fifo:/build/jobserver' "$work/broken/log" || fail "broken: make didn't join the jobserver: $(grep '^make' "$work/broken/log")"
grep -qx 'ninja: none' "$work/broken/log" || fail "broken: ninja is on PATH though not installed"
[[ ! -d $work/broken/files ]] || fail "broken: uploaded files"
echo "ok"

echo "=== log-fail: a build whose log upload fails doesn't finish as succeeded"
commit=$(git -C "$work/src/hello" rev-parse HEAD)
start_publisher "$work/log-fail" --fail-log
if builder \
	-e BUILD_SOURCE_URL="http://127.0.0.1:$port/git/hello.git" \
	-e BUILD_SOURCE_COMMIT="$commit" \
	-e BUILD_SOURCE_PATH=pkg \
	-e BUILD_UPLOAD_URL="http://127.0.0.1:$port/api/v1/builds/test" \
	-e BUILD_UPLOAD_TOKEN_FILE=/run/secrets/upload-token; then
	fail "log-fail: the builder exited 0"
fi
jq -e '.result == "failed" and (.message | test("log"))' "$work/log-fail/finish.json" >/dev/null ||
	fail "log-fail: finish says $(cat "$work/log-fail/finish.json")"
echo "ok"

echo "=== readable token: refused before the PKGBUILD runs"
cp "$work/token" "$work/token-readable"
chmod 0644 "$work/token-readable"
start_publisher "$work/readable"
if token_file=$work/token-readable builder \
	-e BUILD_SOURCE_URL="http://127.0.0.1:$port/git/hello.git" \
	-e BUILD_SOURCE_COMMIT="$commit" \
	-e BUILD_SOURCE_PATH=pkg \
	-e BUILD_UPLOAD_URL="http://127.0.0.1:$port/api/v1/builds/test" \
	-e BUILD_UPLOAD_TOKEN_FILE=/run/secrets/upload-token; then
	fail "readable token: the builder exited 0"
fi
jq -e '.result == "failed" and (.message | test("checking inputs"))' "$work/readable/finish.json" >/dev/null ||
	fail "readable token: finish says $(cat "$work/readable/finish.json")"
grep -q 'the builder user can read' "$work/readable/log" || fail "readable token: the log doesn't say why"
echo "ok"

echo "=== bad input: a malformed commit still reaches the publisher as failed"
start_publisher "$work/bad-input"
if builder \
	-e BUILD_SOURCE_URL="http://127.0.0.1:$port/git/hello.git" \
	-e BUILD_SOURCE_COMMIT=main \
	-e BUILD_UPLOAD_URL="http://127.0.0.1:$port/api/v1/builds/test" \
	-e BUILD_UPLOAD_TOKEN_FILE=/run/secrets/upload-token; then
	fail "bad input: the builder exited 0"
fi
jq -e '.result == "failed" and (.message | test("BUILD_SOURCE_COMMIT"))' "$work/bad-input/finish.json" >/dev/null ||
	fail "bad input: finish says $(cat "$work/bad-input/finish.json" 2>/dev/null)"
echo "ok"

link_srcinfo() {
	ln -s /etc/shadow "$1/.SRCINFO"
}

echo "=== srcinfo link: a .SRCINFO symlink out of the checkout is refused"
commit=$(fixture_repo srcinfo-link link_srcinfo)
start_publisher "$work/srcinfo-link"
if builder \
	-e BUILD_SOURCE_URL="http://127.0.0.1:$port/git/srcinfo-link.git" \
	-e BUILD_SOURCE_COMMIT="$commit" \
	-e BUILD_UPLOAD_URL="http://127.0.0.1:$port/api/v1/builds/test" \
	-e BUILD_UPLOAD_TOKEN_FILE=/run/secrets/upload-token; then
	fail "srcinfo link: the builder exited 0"
fi
jq -e '.result == "failed" and (.message | test("not a regular file"))' "$work/srcinfo-link/finish.json" >/dev/null ||
	fail "srcinfo link: finish says $(cat "$work/srcinfo-link/finish.json" 2>/dev/null)"
echo "ok"

# sign_source DIR: signs DIR/data.txt with a new key, and puts the public key
# where the AUR keeps them, keys/pgp/{fingerprint}.asc.
sign_source() {
	local dir=$1 fpr
	export GNUPGHOME=$work/gnupg
	install -d -m 0700 "$GNUPGHOME"
	gpg --batch --quiet --passphrase '' --quick-gen-key 'aur-operator test <test@example.com>' ed25519 sign never
	fpr=$(gpg --batch --with-colons --list-keys test@example.com | awk -F: '$1 == "fpr" { print $10; exit }')
	echo "signed data" >"$dir/data.txt"
	gpg --batch --quiet --detach-sign --output "$dir/data.txt.sig" "$dir/data.txt"
	mkdir -p "$dir/keys/pgp"
	gpg --batch --armor --export "$fpr" >"$dir/keys/pgp/$fpr.asc"
	sed -i "s/@FPR@/$fpr/" "$dir/PKGBUILD"
	unset GNUPGHOME
}

echo "=== signed: a signed source verifies with the key from keys/pgp"
commit=$(fixture_repo signed sign_source)
start_publisher "$work/signed"
mkdir -p "$work/out/signed"
builder \
	-e BUILD_SOURCE_URL="http://127.0.0.1:$port/git/signed.git" \
	-e BUILD_SOURCE_COMMIT="$commit" \
	-v "$work/out/signed:/out" ||
	fail "signed: the builder failed"
compgen -G "$work/out/signed/aur-operator-signed-1.0-1-any.pkg.tar.zst" >/dev/null || fail "signed: no package in /out"
grep -q Passed < <(grep -A1 'Verifying source file signatures' "$work/out/signed/build.log") ||
	fail "signed: the log shows no signature check"
echo "ok"

echo "=== environment: core_perl on PATH, the locales, a machine-id and gcc -m32"
commit=$(fixture_repo environment)
start_publisher "$work/environment"
mkdir -p "$work/out/environment"
builder \
	-e BUILD_SOURCE_URL="http://127.0.0.1:$port/git/environment.git" \
	-e BUILD_SOURCE_COMMIT="$commit" \
	-v "$work/out/environment:/out" ||
	fail "environment: the builder failed: $(tail -n 20 "$work/out/environment/build.log")"
echo "ok"

# aur PKGBASE COMMIT: build PKGBASE from the AUR at COMMIT, with no upload.
aur() {
	local name=$1 commit=$2 url=https://aur.archlinux.org/$1.git out=$work/out/$1
	echo "=== $name: a real AUR package at a known-good commit, no upload, artifacts in /out"
	mkdir -p "$out" "$work/cache/$name/srcdest"
	ln -s /etc/shadow "$out/build.log"
	builder \
		-e BUILD_SOURCE_URL="$url" \
		-e BUILD_SOURCE_COMMIT="$commit" \
		-v "$out:/out" \
		-v "$work/cache/$name/srcdest:/cache/srcdest" ||
		fail "$name: the builder failed"
	compgen -G "$out/$name-[0-9]*-x86_64.pkg.tar.zst" >/dev/null || fail "$name: no package in /out"
	! compgen -G "$out/$name-debug-*" >/dev/null || fail "$name: built a debug package"
	[[ -f $out/build.log && ! -L $out/build.log ]] || fail "$name: no build.log in /out, or it is still a symlink"
	[[ -n $(podman unshare ls "$work/cache/$name/srcdest") ]] || fail "$name: SRCDEST stayed empty"
	echo "ok"
}

aur yay 3df9b5e64de9f1bc1a39f7ad5c90e7efb650dc95
aur paru f8bb12fcd306aef6a6a8f8790d63e729a76849c9

echo "all builder tests passed"
