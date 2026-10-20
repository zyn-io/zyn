#!/usr/bin/env bash
# Epeaky's site → dist/: the static page; install.sh, the newest release's
# installer (its image named by digest), checked against the release's
# SHA-256 and served with it (install.sh.sha256), so the one-liner on the page
# runs exactly what that release published; and the agent's command line as an
# npm tarball (epeaky-agent.tgz), with its skill as skill.md. Before the first
# release, the repository's installer (scripts/den/root/install.sh).
#
#   ./build.sh && wrangler pages deploy dist --project-name epeaky-site --branch main
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
DEN="$HERE/../cave-den"
SRC="$HERE/../../scripts/den/root/install.sh"
[ -f "$SRC" ] || { echo "no installer at scripts/den/root/install.sh yet: not building" >&2; exit 1; }
# The agent goes out only as committed, like the rest of Epeaky.
if ! git -C "$DEN" diff --quiet HEAD -- agent web/den.js mls/src mls/Cargo.toml mls/Cargo.lock; then
  echo "the agent, den.js or mls/ has uncommitted changes: not building" >&2; exit 1
fi
rm -rf "$HERE/dist" && cp -R "$HERE/public" "$HERE/dist"
# The repository's installer only while GitHub answers that there is no
# release at all; any other failure stops the build, so the pin never drops.
has=$(curl --proto '=https' --tlsv1.2 -sS -o /dev/null -w '%{http_code}' https://api.github.com/repos/zyn-io/epeaky/releases/latest) || has=error
if [ "$has" = 404 ]; then
  echo "note: no release yet; serving the repository's installer (image :latest)" >&2
  cp "$SRC" "$HERE/dist/install.sh"
  (cd "$HERE/dist" && { sha256sum install.sh 2>/dev/null || shasum -a 256 install.sh; } > install.sh.sha256)
else
  [ "$has" = 200 ] || { echo "GitHub's releases did not answer ($has): not building" >&2; exit 1; }
  REL=https://github.com/zyn-io/epeaky/releases/latest/download
  curl --proto '=https' --tlsv1.2 -fsSL "$REL/install.sh" -o "$HERE/dist/install.sh" \
    && curl --proto '=https' --tlsv1.2 -fsSL "$REL/install.sh.sha256" -o "$HERE/dist/install.sh.sha256" \
    || { echo "the release's installer or its SHA-256 did not download: not building" >&2; exit 1; }
  (cd "$HERE/dist" && { sha256sum -c install.sh.sha256 2>/dev/null || shasum -a 256 -c install.sh.sha256; } >/dev/null) \
    || { echo "the release's install.sh does not match its SHA-256: not building" >&2; exit 1; }
  grep -Eq '^RELEASE_IMAGE=ghcr\.io/zyn-io/epeaky@sha256:[0-9a-f]{64}$' "$HERE/dist/install.sh" \
    || { echo "the release's install.sh names no image digest: not building" >&2; exit 1; }
fi
(cd "$DEN/mls" && ./build.sh >/dev/null) && "$DEN/agent/build.sh" >/dev/null
TGZ=$(cd "$DEN/agent" && npm pack --silent --pack-destination "$HERE/dist")
mv "$HERE/dist/$TGZ" "$HERE/dist/epeaky-agent.tgz"
cp "$DEN/agent/skill/epeaky/SKILL.md" "$HERE/dist/skill.md"
cp "$DEN/agent/skill/epeaky-host/SKILL.md" "$HERE/dist/host-skill.md"
echo "site in $HERE/dist (install.sh $(wc -c < "$HERE/dist/install.sh" | tr -d ' ') bytes, epeaky-agent.tgz $(wc -c < "$HERE/dist/epeaky-agent.tgz" | tr -d ' ') bytes)"
