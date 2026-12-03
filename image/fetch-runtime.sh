#!/usr/bin/env bash
# Download containerd + kubelet (linux/amd64|arm64) into out/runtime/.
# Official containerd/kubelet binaries are dynamically linked against glibc; the
# Pertisk rootfs is musl-based, so we also vendor the glibc loader + shared libs.
#
# Versions (override any pin; use `latest` to resolve at fetch time):
#   K8S_VER=v1.36.3|latest          (default: latest → dl.k8s.io/release/stable.txt,
#                                   then GitHub kubernetes/kubernetes)
#   CONTAINERD_VER=2.0.5|latest     (default: latest GitHub release, strip leading v)
#   RUNC_VER=v1.2.6|latest
#   CNI_VER=v1.6.2|latest
#   CRIO_VER=v1.36.3|match          (default: same tag as K8S_VER)
#   PERTISK_RUNTIME_LATEST=1        force all components to latest
#
# Downloads retry, and a runner that cannot resolve dl.k8s.io falls back to
# DNS-over-HTTPS (1.1.1.1, then 8.8.8.8) plus curl --resolve. Version lookups
# run inside $(...), where set -e is ignored, so each resolver returns non-zero
# itself instead of turning a failed curl into the tag "v".
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${ROOT}/out/runtime"
mkdir -p "${OUT}/usr/local/bin" "${OUT}/opt/cni/bin"

ARCH="${PERTISK_ARCH:-amd64}"

case "${ARCH}" in
  amd64|x86_64) ARCH=amd64; PLATFORM=linux/amd64 ;;
  arm64|aarch64) ARCH=arm64; PLATFORM=linux/arm64 ;;
  *) echo "unsupported PERTISK_ARCH=${ARCH}" >&2; exit 1 ;;
esac

# One curl attempt. resolve is "host:443:ip" or empty.
curl_once() {
  local url="$1" dest="$2" max_time="$3" method="$4" resolve="$5"
  local -a cmd=(curl -fsSL --max-time "${max_time}")
  if [[ "${method}" == "HEAD" ]]; then
    cmd+=(-I -o /dev/null)
  fi
  if [[ -n "${resolve}" ]]; then
    cmd+=(--resolve "${resolve}")
  fi
  if [[ -n "${dest}" && "${method}" != "HEAD" ]]; then
    rm -f "${dest}"
    cmd+=(-o "${dest}")
  fi
  cmd+=("${url}")
  "${cmd[@]}"
}

# Public resolvers, by IP, so a broken system resolver cannot block the lookup.
doh_ipv4() {
  local host="$1" json ip endpoint
  for endpoint in \
    "https://1.1.1.1/dns-query?name=${host}&type=A" \
    "https://8.8.8.8/resolve?name=${host}&type=A"
  do
    json="$(curl -fsSL --max-time 15 -H 'accept: application/dns-json' "${endpoint}" 2>/dev/null || true)"
    ip="$(printf '%s' "${json}" | grep -oE '[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+' | head -1)"
    if [[ -n "${ip}" ]]; then
      printf '%s\n' "${ip}"
      return 0
    fi
  done
  return 1
}

# Fetch URL to stdout, or to dest when given. Retries transient errors.
# DNS failure (curl exit 6) skips the system resolver and uses DoH.
# Optional 4th arg HEAD checks the URL without saving a body (404 returns 22).
curl_fetch() {
  local url="$1"
  local dest="${2:-}"
  local max_time="${3:-60}"
  local method="${4:-GET}"
  local host attempt rc ip
  host="$(printf '%s\n' "${url}" | sed -E 's#https://([^/:]+).*#\1#')"
  rc=1
  for attempt in 1 2 3; do
    curl_once "${url}" "${dest}" "${max_time}" "${method}" "" && return 0
    rc=$?
    if [[ "${rc}" -eq 22 || "${rc}" -eq 6 ]]; then
      break
    fi
    sleep "${attempt}"
  done
  if [[ "${rc}" -eq 22 ]]; then
    return 22
  fi
  echo "could not resolve ${host} for ${url}; trying DNS-over-HTTPS" >&2
  ip="$(doh_ipv4 "${host}")" || {
    echo "DNS-over-HTTPS lookup failed for ${host}" >&2
    return 1
  }
  echo "resolved ${host} -> ${ip}" >&2
  curl_once "${url}" "${dest}" "${max_time}" "${method}" "${host}:443:${ip}"
}

require_semver() {
  local name="$1" v="$2" kind="${3:-tag}"
  local pat='v[0-9]*.[0-9]*.[0-9]*'
  if [[ "${kind}" == "bare" ]]; then
    pat='[0-9]*.[0-9]*.[0-9]*'
  fi
  case "${v}" in
    ${pat}) return 0 ;;
  esac
  echo "failed to resolve ${name} (got '${v:-empty}')" >&2
  return 1
}

# Resolve "latest" / empty via public APIs. Fail closed if lookup fails.
gh_latest_tag() {
  local repo="$1" tag
  tag="$(curl_fetch "https://api.github.com/repos/${repo}/releases/latest" \
    | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p')" || return 1
  tag="${tag%%$'\n'*}"
  if [[ -z "${tag}" ]]; then
    echo "GitHub ${repo} latest release has no tag_name" >&2
    return 1
  fi
  printf '%s\n' "${tag}"
}

resolve_k8s() {
  local v="${1:-}"
  if [[ -z "${v}" || "${v}" == "latest" ]]; then
    v="$(curl_fetch https://dl.k8s.io/release/stable.txt | tr -d '[:space:]')" || v=""
    if [[ -z "${v}" ]]; then
      echo "dl.k8s.io/release/stable.txt unavailable; using GitHub kubernetes/kubernetes latest" >&2
      v="$(gh_latest_tag kubernetes/kubernetes)" || return 1
    fi
  fi
  case "${v}" in
    v[0-9]*) printf '%s\n' "${v}" ;;
    [0-9]*) printf 'v%s\n' "${v}" ;;
    *)
      echo "invalid Kubernetes version '${v}'" >&2
      return 1
      ;;
  esac
}

resolve_containerd() {
  local v="${1:-}"
  if [[ -z "${v}" || "${v}" == "latest" ]]; then
    v="$(gh_latest_tag containerd/containerd)" || return 1
  fi
  # Tarball name uses bare semver (no leading v).
  v="${v#v}"
  [[ -n "${v}" ]] || return 1
  printf '%s\n' "${v}"
}

resolve_tag() {
  local repo="$1"
  local v="${2:-}"
  if [[ -z "${v}" || "${v}" == "latest" ]]; then
    v="$(gh_latest_tag "${repo}")" || return 1
  fi
  case "${v}" in
    v[0-9]*) printf '%s\n' "${v}" ;;
    [0-9]*) printf 'v%s\n' "${v}" ;;
    *)
      echo "invalid ${repo} version '${v}'" >&2
      return 1
      ;;
  esac
}

if [[ "${PERTISK_RUNTIME_LATEST:-0}" == "1" ]]; then
  K8S_VER=latest
  CONTAINERD_VER=latest
  RUNC_VER=latest
  CNI_VER=latest
  CRIO_VER=match
fi

# Defaults: latest stable (override with explicit pins for reproducible builds).
K8S_VER="$(resolve_k8s "${K8S_VER:-latest}")" || exit 1
CONTAINERD_VER="$(resolve_containerd "${CONTAINERD_VER:-latest}")" || exit 1
RUNC_VER="$(resolve_tag opencontainers/runc "${RUNC_VER:-latest}")" || exit 1
CNI_VER="$(resolve_tag containernetworking/plugins "${CNI_VER:-latest}")" || exit 1
require_semver "Kubernetes" "${K8S_VER}" || exit 1
require_semver "containerd" "${CONTAINERD_VER}" bare || exit 1
require_semver "runc" "${RUNC_VER}" || exit 1
require_semver "CNI plugins" "${CNI_VER}" || exit 1

# CRI-O static bundles live on the upstream GCS bucket and match the kubelet tag
# (v1.36.3 → cri-o.amd64.v1.36.3.tar.gz). The bundle includes crio, conmon, pinns, crun.
resolve_crio() {
  local k8s="$1"
  local v="${2:-}"
  if [[ -z "${v}" || "${v}" == "match" || "${v}" == "latest" ]]; then
    v="${k8s}"
  fi
  case "${v}" in
    v*) ;;
    *) v="v${v}" ;;
  esac
  require_semver "cri-o" "${v}" || return 1
  local url="https://storage.googleapis.com/cri-o/artifacts/cri-o.${ARCH}.${v}.tar.gz"
  if ! curl_fetch "${url}" "" 30 HEAD; then
    echo "CRI-O bundle not found: ${url}" >&2
    return 1
  fi
  printf '%s\n' "${v}"
}

CRIO_VER="$(resolve_crio "${K8S_VER}" "${CRIO_VER:-match}")" || exit 1
require_semver "cri-o" "${CRIO_VER}" || exit 1

echo "==> versions: kubelet=${K8S_VER} containerd=${CONTAINERD_VER} runc=${RUNC_VER} cni=${CNI_VER} crio=${CRIO_VER} arch=${ARCH}"
{
  echo "K8S_VER=${K8S_VER}"
  echo "CONTAINERD_VER=${CONTAINERD_VER}"
  echo "RUNC_VER=${RUNC_VER}"
  echo "CNI_VER=${CNI_VER}"
  echo "CRIO_VER=${CRIO_VER}"
  echo "ARCH=${ARCH}"
  echo "FETCHED_AT=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
} > "${OUT}/versions.txt"

echo "==> containerd ${CONTAINERD_VER} (${ARCH})"
TMP="$(mktemp -d)"
trap 'rm -rf "${TMP}"' EXIT

curl_fetch \
  "https://github.com/containerd/containerd/releases/download/v${CONTAINERD_VER}/containerd-${CONTAINERD_VER}-linux-${ARCH}.tar.gz" \
  "${TMP}/containerd.tgz" 300
tar -xzf "${TMP}/containerd.tgz" -C "${TMP}"
cp "${TMP}/bin/containerd" "${TMP}/bin/containerd-shim-runc-v2" "${TMP}/bin/ctr" "${OUT}/usr/local/bin/"
chmod +x "${OUT}/usr/local/bin/"*

echo "==> kubelet ${K8S_VER}"
curl_fetch \
  "https://dl.k8s.io/release/${K8S_VER}/bin/linux/${ARCH}/kubelet" \
  "${OUT}/usr/local/bin/kubelet" 300
chmod +x "${OUT}/usr/local/bin/kubelet"

echo "==> runc ${RUNC_VER}"
curl_fetch \
  "https://github.com/opencontainers/runc/releases/download/${RUNC_VER}/runc.${ARCH}" \
  "${OUT}/usr/local/bin/runc" 300
chmod +x "${OUT}/usr/local/bin/runc"

echo "==> cri-o ${CRIO_VER} (${ARCH})"
curl_fetch \
  "https://storage.googleapis.com/cri-o/artifacts/cri-o.${ARCH}.${CRIO_VER}.tar.gz" \
  "${TMP}/crio.tgz" 300
tar -xzf "${TMP}/crio.tgz" -C "${TMP}"
for b in crio conmon pinns crun; do
  src="$(find "${TMP}/cri-o" -type f -name "${b}" | head -1)"
  if [[ -z "${src}" ]]; then
    echo "cri-o bundle missing ${b}" >&2
    exit 1
  fi
  cp "${src}" "${OUT}/usr/local/bin/${b}"
  chmod +x "${OUT}/usr/local/bin/${b}"
done

echo "==> CNI plugins ${CNI_VER} (loopback, bridge, host-local, portmap)"
curl_fetch \
  "https://github.com/containernetworking/plugins/releases/download/${CNI_VER}/cni-plugins-linux-${ARCH}-${CNI_VER}.tgz" \
  "${TMP}/cni.tgz" 300
tar -xzf "${TMP}/cni.tgz" -C "${OUT}/opt/cni/bin" \
  ./loopback ./bridge ./host-local ./portmap
chmod +x "${OUT}/opt/cni/bin/"*

echo "==> vendoring glibc loader + libs for containerd/kubelet (${PLATFORM})"
if ! command -v docker >/dev/null 2>&1; then
  echo "docker is required to vendor glibc for runtime binaries" >&2
  exit 1
fi
DOCKER_NET=()
if [[ "$(uname -s)" == Linux ]]; then
  DOCKER_NET+=(--network host)
fi
# Always run amd64 container. For arm64, cross-install libc6:arm64 and copy the
# foreign-arch libs without ever executing aarch64 code (QEMU binfmt unavailable).
case "$(uname -m)" in
  x86_64 | amd64) HOST_PLATFORM=linux/amd64 ;;
  aarch64 | arm64) HOST_PLATFORM=linux/arm64 ;;
  *) HOST_PLATFORM=linux/amd64 ;;
esac
docker run --rm \
  --platform "${HOST_PLATFORM}" \
  ${DOCKER_NET[@]+"${DOCKER_NET[@]}"} \
  -v "${OUT}:/out" \
  -v "${ROOT}/image/apt-retry.sh:/apt-retry.sh:ro" \
  -e "TARGET_ARCH=${ARCH}" \
  debian:bookworm-slim \
  bash -c '
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
TARGET_ARCH="${TARGET_ARCH}"
if [ "${TARGET_ARCH}" = "amd64" ]; then
  sh /apt-retry.sh libc6
else
  dpkg --add-architecture arm64
  sh /apt-retry.sh libc6:arm64
fi
mkdir -p /out/lib64 /out/lib/x86_64-linux-gnu /out/lib/aarch64-linux-gnu /out/lib

if [ "${TARGET_ARCH}" = "amd64" ]; then
  # Native: use ldd to find deps.
  copy_deps() {
    local bin="$1"
    if ! ldd "$bin" >/tmp/ldd.out 2>/dev/null; then
      return 0
    fi
    while read -r line; do
      lib=""
      if [[ "$line" == *" => /"* ]]; then
        lib="${line#* => }"
        lib="${lib%% *}"
      elif [[ "$line" == /* ]]; then
        lib="${line%% *}"
      fi
      [[ -n "$lib" && -e "$lib" ]] || continue
      case "$lib" in
        /lib64/*)
          mkdir -p /out/lib64
          cp -aL "$lib" "/out/lib64/$(basename "$lib")"
          ;;
        /lib/x86_64-linux-gnu/*|/usr/lib/x86_64-linux-gnu/*)
          mkdir -p /out/lib/x86_64-linux-gnu
          cp -aL "$lib" "/out/lib/x86_64-linux-gnu/$(basename "$lib")"
          ;;
        /lib/*)
          mkdir -p /out/lib
          cp -aL "$lib" "/out/lib/$(basename "$lib")"
          ;;
      esac
    done < /tmp/ldd.out
  }
  for b in containerd kubelet ctr containerd-shim-runc-v2; do
    copy_deps "/out/usr/local/bin/$b"
  done
  if [[ -e /lib64/ld-linux-x86-64.so.2 ]]; then
    mkdir -p /out/lib64
    cp -aL /lib64/ld-linux-x86-64.so.2 /out/lib64/
  fi
else
  # arm64: cannot ldd the foreign binaries. Copy all glibc libs from the
  # cross-installed libc6:arm64 package.
  for lib in /lib/aarch64-linux-gnu/lib*.so* /usr/lib/aarch64-linux-gnu/lib*.so*; do
    [ -e "$lib" ] || continue
    mkdir -p /out/lib/aarch64-linux-gnu
    cp -aL "$lib" "/out/lib/aarch64-linux-gnu/$(basename "$lib")" 2>/dev/null || true
  done
  if [ -e /lib/ld-linux-aarch64.so.1 ]; then
    mkdir -p /out/lib
    cp -aL /lib/ld-linux-aarch64.so.1 /out/lib/
  fi
fi
'

# Fail loudly if glibc loader is missing — without it, containerd shows as
# "absent" on the node (dynamic linker can't exec the binary).
case "${ARCH}" in
  amd64)
    if [[ ! -e "${OUT}/lib64/ld-linux-x86-64.so.2" ]]; then
      echo "ERROR: missing ${OUT}/lib64/ld-linux-x86-64.so.2 after glibc vendor" >&2
      exit 1
    fi
    if [[ ! -e "${OUT}/lib/x86_64-linux-gnu/libc.so.6" ]]; then
      echo "ERROR: missing glibc libc.so.6 under ${OUT}/lib/x86_64-linux-gnu/" >&2
      exit 1
    fi
    ;;
  arm64)
    if [[ ! -e "${OUT}/lib/ld-linux-aarch64.so.1" ]]; then
      echo "ERROR: missing ${OUT}/lib/ld-linux-aarch64.so.1 after glibc vendor" >&2
      exit 1
    fi
    if [[ ! -e "${OUT}/lib/aarch64-linux-gnu/libc.so.6" ]]; then
      echo "ERROR: missing glibc libc.so.6 under ${OUT}/lib/aarch64-linux-gnu/" >&2
      exit 1
    fi
    ;;
esac

echo "==> runtime tree ready at ${OUT}"
cat "${OUT}/versions.txt"
find "${OUT}" -type f | sort
ls -lh "${OUT}/usr/local/bin/"
du -sh "${OUT}"
