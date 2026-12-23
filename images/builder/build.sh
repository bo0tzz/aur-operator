#!/usr/bin/env bash
# aur-operator builder entrypoint. Builds one pkgbase at one commit and uploads
# the unsigned packages and the build log to the publisher.
#
# Contract: docs/design.md § 3 "Builder image". Inputs are env vars and files
# under /config and /cache; outputs are the uploads (or /out without
# BUILD_UPLOAD_URL). Exit 0 only when the build and the upload succeeded.
set -euo pipefail
shopt -s nullglob

readonly BUILDER=builder
readonly SRC=/build/src     # the PKGBUILD repo, owned by the builder
readonly PKGDEST=/build/pkg # this run's packages, so /out's old files never upload
readonly OUT=/out
# Root-only scratch: the log, the stage marker and the auth header. The
# builder user can't read it, so a PKGBUILD can't read the upload token.
readonly STATE=/run/aur-operator
readonly LOG=$STATE/build.log
readonly STAGED=$STATE/pkg

# Messages go to stderr, so functions can print results on stdout.
log() { printf '==> aur-operator: %s\n' "$*" >&2; }
die() {
	log "ERROR: $*"
	exit 1
}

# The current stage, for the finish message.
stage() {
	printf '%s\n' "$1" >"$STATE/stage"
	log "$1"
}

# Run a command as the builder user: no capabilities, no new privileges, and a
# clean environment without the upload settings.
as_builder() {
	setpriv --reuid="$BUILDER" --regid="$BUILDER" --init-groups \
		--inh-caps=-all --bounding-set=-all --no-new-privs \
		env -i \
		HOME="/home/$BUILDER" USER="$BUILDER" LOGNAME="$BUILDER" \
		PATH=/usr/local/sbin:/usr/local/bin:/usr/bin \
		LANG=C.UTF-8 TERM=dumb \
		${BUILD_SRCDEST:+SRCDEST="$BUILD_SRCDEST"} \
		${BUILD_CCACHE_DIR:+CCACHE_DIR="$BUILD_CCACHE_DIR"} \
		PKGDEST="$PKGDEST" \
		"$@"
}

check_inputs() {
	stage "checking inputs"
	[[ -n ${BUILD_SOURCE_URL:-} ]] || die "BUILD_SOURCE_URL is not set"
	[[ ${BUILD_SOURCE_COMMIT:-} =~ ^([0-9a-f]{40}|[0-9a-f]{64})$ ]] ||
		die "BUILD_SOURCE_COMMIT must be a full commit hash, got '${BUILD_SOURCE_COMMIT:-}'"
	if [[ -n ${BUILD_UPLOAD_URL:-} ]]; then
		[[ -n ${BUILD_UPLOAD_TOKEN_FILE:-} ]] || die "BUILD_UPLOAD_URL is set but BUILD_UPLOAD_TOKEN_FILE is not"
		[[ -r $BUILD_UPLOAD_TOKEN_FILE ]] || die "cannot read BUILD_UPLOAD_TOKEN_FILE $BUILD_UPLOAD_TOKEN_FILE"
		# The PKGBUILD runs as the builder and must not get the token.
		! as_builder test -r "$BUILD_UPLOAD_TOKEN_FILE" ||
			die "the builder user can read $BUILD_UPLOAD_TOKEN_FILE; mount it readable by root only (mode 0400 or 0600)"
	fi
}

setup_pacman() {
	stage "setting up pacman"
	if [[ -f /config/pacman.conf ]]; then
		cp /config/pacman.conf /etc/pacman.conf
	else
		log "no /config/pacman.conf, using the image's default (official repos only)"
	fi

	pacman-key --init
	pacman-key --populate archlinux
	local key fpr
	for key in /config/keys/*.asc; do
		log "trusting key $key"
		pacman-key --add "$key"
		# Locally sign each primary key in the file.
		while read -r fpr; do
			pacman-key --lsign-key "$fpr"
		done < <(gpg --batch --with-colons --import-options show-only --import "$key" 2>/dev/null |
			awk -F: '$1 == "pub" { want = 1; next } want && $1 == "fpr" { print $10; want = 0 }')
	done
}

setup_makepkg() {
	if [[ -f /config/makepkg.conf ]]; then
		cp /config/makepkg.conf /etc/makepkg.conf.d/50-profile.conf
	fi

	BUILD_SRCDEST=
	if [[ -d /cache/srcdest ]]; then
		chown "$BUILDER:$BUILDER" /cache/srcdest
		BUILD_SRCDEST=/cache/srcdest
	fi

	BUILD_CCACHE_DIR=
	if [[ -d /cache/ccache ]]; then
		chown "$BUILDER:$BUILDER" /cache/ccache
		BUILD_CCACHE_DIR=/cache/ccache
		# Last, so the profile can't turn it off by setting BUILDENV.
		cat >/etc/makepkg.conf.d/90-ccache.conf <<-'EOF'
			BUILDENV=("${BUILDENV[@]/#!ccache/ccache}")
			[[ " ${BUILDENV[*]} " == *" ccache "* ]] || BUILDENV+=(ccache)
		EOF
	fi

	install -d -o "$BUILDER" -g "$BUILDER" "$SRC" "$PKGDEST"
}

fetch_source() {
	stage "fetching $BUILD_SOURCE_URL at $BUILD_SOURCE_COMMIT"
	as_builder git init --quiet "$SRC"
	as_builder git -C "$SRC" remote add origin "$BUILD_SOURCE_URL"
	# Fetching one commit by hash is fast but not every server allows it.
	if ! as_builder git -C "$SRC" fetch --quiet --depth 1 origin "$BUILD_SOURCE_COMMIT"; then
		log "shallow fetch of the commit failed, fetching everything"
		as_builder git -C "$SRC" fetch --quiet origin '+refs/heads/*:refs/remotes/origin/*'
	fi
	as_builder git -C "$SRC" -c advice.detachedHead=false checkout --quiet "$BUILD_SOURCE_COMMIT"
	[[ $(as_builder git -C "$SRC" rev-parse HEAD) == "$BUILD_SOURCE_COMMIT" ]] ||
		die "checked out the wrong commit"

	local dir
	dir=$(realpath -e "$SRC/${BUILD_SOURCE_PATH:-}") || die "BUILD_SOURCE_PATH '${BUILD_SOURCE_PATH:-}' does not exist"
	[[ $dir == "$SRC" || $dir == "$SRC"/* ]] || die "BUILD_SOURCE_PATH '$BUILD_SOURCE_PATH' leaves the repository"
	[[ -f $dir/PKGBUILD ]] || die "no PKGBUILD in '${BUILD_SOURCE_PATH:-.}'"
	BUILD_DIR=$dir
}

# Prints the build's dependencies from .SRCINFO, one per line, with their
# version constraints: depends, makedepends and checkdepends of the pkgbase
# and every split package, generic and for this arch.
dependencies() {
	local srcinfo=$BUILD_DIR/.SRCINFO carch
	if [[ ! -f $srcinfo ]]; then
		log "no .SRCINFO in the repository, generating it"
		srcinfo=$STATE/.SRCINFO
		(cd "$BUILD_DIR" && as_builder makepkg --printsrcinfo) >"$srcinfo"
	fi
	# shellcheck disable=SC1090,SC1091,SC2153 # sourcing makepkg's config sets CARCH
	carch=$(
		set +u
		source /etc/makepkg.conf
		for f in /etc/makepkg.conf.d/*.conf; do source "$f"; done
		printf '%s' "$CARCH"
	)
	awk -v carch="$carch" '
		{ sub(/^[ \t]+/, "") }
		match($0, /^[a-z_0-9]+ = /) {
			key = substr($0, 1, RLENGTH - 3); value = substr($0, RLENGTH + 1)
			if (value != "" && key ~ "^(depends|makedepends|checkdepends)(_" carch ")?$") print value
		}' "$srcinfo" | sort -u
}

install_dependencies() {
	stage "installing dependencies"
	local list deps=() dep
	# A name, then an optional constraint. Nothing pacman could take as an option.
	local valid="^[A-Za-z0-9@_+][A-Za-z0-9@._+-]*([<>]?=?[A-Za-z0-9@._+:~-]+)?$"
	list=$(dependencies)
	[[ -z $list ]] || mapfile -t deps <<<"$list"
	for dep in "${deps[@]}"; do
		[[ $dep =~ $valid ]] ||
			die "invalid dependency '$dep' in .SRCINFO"
	done
	log "dependencies: ${deps[*]:-(none)}"
	# A full upgrade along with the install, so the pod never has a partial
	# upgrade. pacman -S takes version constraints ("foo>=1.2") and provides.
	pacman -Syu --noconfirm --needed -- "${deps[@]}"
}

# Nothing the PKGBUILD started may outlive the build: it could change the
# packages after they were checked, or hold the log pipe open.
kill_builder() {
	pkill -KILL -u "$BUILDER" || true
}

build() {
	stage "building"
	(cd "$BUILD_DIR" && as_builder makepkg --noconfirm --nosign)
	kill_builder
}

# The packages this run built, by filename: regular files only, so a symlink
# the build left can't point the root step at another file.
packages() {
	local f name
	for f in "$PKGDEST"/*.pkg.tar*; do
		name=${f##*/}
		[[ $name == *.sig ]] && continue
		[[ -f $f && ! -L $f ]] || die "$name is not a regular file"
		[[ $name =~ ^[A-Za-z0-9@._+:-]+$ ]] || die "unexpected package filename '$name'"
		printf '%s\n' "$name"
	done
}

# All of the build except the finish call, logged to $LOG.
run() {
	trap kill_builder EXIT
	check_inputs
	setup_pacman
	setup_makepkg
	fetch_source
	install_dependencies
	build

	stage "collecting packages"
	local list files=() f
	list=$(packages)
	[[ -z $list ]] || mapfile -t files <<<"$list"
	((${#files[@]})) || die "makepkg produced no packages"
	# Copied with the builder's read access into root-only staging, which is
	# all that is uploaded.
	install -d -m 0700 "$STAGED"
	for f in "${files[@]}"; do
		as_builder cat -- "$PKGDEST/$f" >"$STAGED/$f"
	done
	cp -- "${files[@]/#/$STAGED/}" "$OUT"/
	printf '%s\n' "${files[@]}" >"$STATE/files"
	log "built: ${files[*]}"

	if [[ -n ${BUILD_UPLOAD_URL:-} ]]; then
		stage "uploading packages"
		for f in "${files[@]}"; do
			upload PUT "/files/$(jq -rn --arg f "$f" '$f | @uri')" -T "$STAGED/$f"
		done
	fi
	stage "done"
}

# upload METHOD PATH CURL_ARGS... sends one request to the publisher. The
# token is re-read every time, since kubelet rotates it, and goes in a header
# file so it never shows in a process's arguments.
upload() {
	local method=$1 path=$2
	shift 2
	printf 'Authorization: Bearer %s\n' "$(tr -d '\n' <"$BUILD_UPLOAD_TOKEN_FILE")" >"$STATE/auth"
	curl --silent --show-error --fail-with-body \
		--retry 5 --retry-all-errors --retry-delay 2 \
		--request "$method" --header @"$STATE/auth" \
		"$@" "${BUILD_UPLOAD_URL%/}$path" || return
	echo
}

finish() {
	local result=$1 message=$2 files=()
	[[ $result == succeeded ]] && mapfile -t files <"$STATE/files"
	upload POST /finish --header 'Content-Type: application/json' --data-binary @- < <(
		jq -n --arg result "$result" --arg message "$message" \
			'{result: $result, files: $ARGS.positional, message: $message}' \
			--args "${files[@]}"
	)
}

main() {
	install -d -m 0700 "$STATE"
	: >"$STATE/stage"

	# Keep going after a failed build, to upload its log. The subshell turns
	# errexit back on for the build itself.
	local rc
	set +e
	(
		set -e
		run
	) 2>&1 | tee "$LOG"
	rc=${PIPESTATUS[0]}
	set -e

	# In case the subshell died before its trap could run.
	kill_builder

	local result=succeeded message=""
	if ((rc != 0)); then
		result=failed
		message="failed while $(<"$STATE/stage") (exit $rc)"
		log "$message"
	fi

	if [[ -z ${BUILD_UPLOAD_URL:-} || -z ${BUILD_UPLOAD_TOKEN_FILE:-} ]]; then
		cp "$LOG" "$OUT/build.log" || {
			log "ERROR: copying the log to $OUT failed"
			return 1
		}
		return "$rc"
	fi

	# The log and finish go up even when the build failed. Without its log,
	# a build doesn't count as succeeded.
	if ! upload PUT /log --header 'Content-Type: text/plain; charset=utf-8' -T "$LOG"; then
		log "ERROR: uploading the log failed"
		[[ $result == failed ]] || message="uploading the log failed"
		result=failed rc=1
	fi
	finish "$result" "$message" || {
		log "ERROR: the finish call failed"
		return 1
	}
	return "$rc"
}

main "$@"
