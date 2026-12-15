#!/usr/bin/env bash
# provision-remote-vm.sh - one-time root preparation of an optional remote Linux host
# (a cloud VM or a personal server) for agent-orchestrator, P0 scope only (DESIGN
# §19.4 item 3 "원격 Linux 호스트 1회 root 준비 계약 (선택. P0는 측정 준비만, 1~5는 P1c)").
#
# Remote hosts are optional (owner decision 2026-12-06): without one, orch runs on the
# Mac alone and this script is not used. A human reviews this file, then runs it once
# as root on the target host (§19.4).
#
# What P0 sets up, and nothing else (§14 P0, only when a remote host exists: a 24 h
# record of the host's MemAvailable and PSI, taken by an account that is not a worker):
#   - system account orch-metrics: measuring only, never a worker (§17.1: workers must
#     not be able to forge measurements). No login shell, no home, locked password,
#     no group but its own, no sudo.
#   - /opt/agent-orchestrator/src: the measurement code (orch/__init__.py and
#     orch/measure/*.py) copied from --src. root:root, dirs 0755, files 0644, no
#     symlinks, listed in /opt/agent-orchestrator/MANIFEST.sha256. Next to it,
#     /opt/agent-orchestrator/apply-options (root 0644, no secrets) keeps the --python,
#     --record-name, --hours, --interval and --cgroup values apply used: a later apply,
#     --start and --check take them unless given again (each value's source is printed;
#     --check gives a FAIL line naming an option given with another value). It is read
#     only after the host checks, and only while root alone can change it.
#   - /var/lib/orch-metrics (0700 orch-metrics): the record files.
#   - orch-metrics-record.service: a hardened unit that runs
#     `python3 -m orch.measure.record linux` every 5 s for 24 h (§17.2 "원격 5초").
#     It is not enabled at boot; --start starts it, --stop stops it. ExecStart= names
#     the file --python resolves to, and only if root alone can change that file and
#     every directory and symlink on the way to it; after a distro Python upgrade moves
#     the python3 link, apply again (--check reports the unit as different until then).
# The recorder can also take per-worker cgroup values (--cgroup), but P0 starts no
# workers, so those values are a P1c entry check (below).
#
# Modes:
#   (default)  apply, as root, idempotent. Add --start to start the recorder after.
#   --check    verify everything apply set up; PASS/FAIL lines; exit 1 on any FAIL.
#   --dry-run  print every action without doing it. With --root DIR, files are also
#              rendered under DIR (a scratch tree) so they can be reviewed or tested.
#   --probe    read-only key=value report of the host; needs no root, changes nothing.
#              Run as root, it runs no program that another account could change, its
#              own helpers included. bash itself and its start environment (BASH_ENV,
#              exported functions) come from the caller: start it with sudo bash.
#   --stop     stop the recorder.
#
# Never touched: SSH config, firewall, existing accounts, docker, agy/claude logins.
# The only agy/claude call is `--version` in --probe.
#
# P1c extends this script with items 1-5 of DESIGN §19.4 item 3; none of this is
# implemented here (§17.1, §19.4 item 3):
#   - worker account pools orch-w1..N and agy-w1..K
#   - AuthorizedKeysFile /etc/ssh/authorized_keys/%u (root-owned, outside HOME) for all
#     accounts, and the rest of the SSH hardening of §17.1
#   - orch-mgr restricted SSH account (shell /bin/sh, root-owned start files,
#     authorized_keys restrict,command=...), the fixed helper
#     /usr/local/libexec/orch-agent-ctl (root 0755) and a minimal sudoers rule for it
#   - packages bubblewrap, socat, git and pinned claude / agy >= 1.5.24
#   - rootless docker: /etc/subuid and subgid, loginctl enable-linger,
#     user@.service Delegate=memory pids cpu cpuset
#   - AppArmor bwrap user-namespace profile (Ubuntu)
#   - worker egress policy IPAddressDeny=169.254.0.0/16 100.64.0.0/10 RFC1918 ... and
#     the network isolation checks (§19.4 item 3.5)
#
# The P1c entry checks run only when a remote host exists (§14 P1c "시작 전 확인"):
# the manual checks manual-linux-agy-token-location, manual-linux-r2-token-mount,
# manual-linux-claude-sandbox-halt and manual-linux-footprint, and the per-worker
# cgroup part of manual-linux-24h-record. Until P1c grows this script they need, made
# by hand, an agy-w account, rootless docker and a systemd-run worker unit named
# orch-*.service.
#
# Exit codes: 0 ok, 1 failure or FAIL in --check, 2 usage, 3 not Linux,
# 4 not Ubuntu/Debian (see --force-distro), 5 needs root.

# Plain POSIX first, so `sh provision-remote-vm.sh` fails with a clear message.
if [ -z "${BASH_VERSION:-}" ]; then
  echo "provision-remote-vm.sh: run it with bash" >&2
  exit 2
fi
if [ "${BASH_VERSINFO[0]}" -lt 4 ] || { [ "${BASH_VERSINFO[0]}" -eq 4 ] && [ "${BASH_VERSINFO[1]}" -lt 4 ]; }; then
  echo "provision-remote-vm.sh: needs bash >= 4.4 (this is bash $BASH_VERSION)" >&2
  exit 2
fi

set -euo pipefail
umask 022

readonly EXIT_FAIL=1 EXIT_USAGE=2 EXIT_NOT_LINUX=3 EXIT_DISTRO=4 EXIT_NOT_ROOT=5

readonly METRICS_USER=orch-metrics
readonly NOLOGIN=/usr/sbin/nologin
readonly NO_HOME=/nonexistent
readonly CODE_ROOT=/opt/agent-orchestrator
readonly CODE_DIR=$CODE_ROOT/src
readonly MANIFEST=$CODE_ROOT/MANIFEST.sha256
readonly OPTIONS_FILE=$CODE_ROOT/apply-options
readonly STATE_DIR=/var/lib/orch-metrics
readonly UNIT_NAME=orch-metrics-record.service
readonly UNIT_PATH=/etc/systemd/system/$UNIT_NAME
readonly MIN_PY_MINOR=12 # python >= 3.12 (pyproject requires-python)
# An interpreter path ExecStart may hold: no spaces, quotes, % or $.
readonly EXEC_PATH_RE='^/[A-Za-z0-9._/+@-]+$'

# No dirname: this runs before root_only_path, so as root it must run nothing from PATH.
case ${BASH_SOURCE[0]} in
  */*) SCRIPT_DIR=${BASH_SOURCE[0]%/*} ;;
  *) SCRIPT_DIR=. ;;
esac
SCRIPT_DIR=$(cd -P -- "${SCRIPT_DIR:-/}" && pwd)
readonly SCRIPT_DIR
# The PATH the script was started with. As root, --probe looks its own helper commands up
# on a root-only PATH (root_only_path) and finds the programs it reports on here.
CALLER_PATH=$PATH

MODE=apply
START=0
DRY_RUN=0
FORCE_DISTRO=0
NO_CLI=0
STAGE_ROOT=""
SRC=""
SRC_GIVEN=0
PYTHON=/usr/bin/python3
RECORD_NAME=p0-linux
HOURS=24
INTERVAL=5
CGROUPS=()
PROBE_USERS=()
SRC_FILES=()
# Options given on the command line (python, record_name, hours, interval, cgroup).
declare -A GIVEN=()
# Where each unit option's value came from: "command line", the options file, "default".
declare -A OPTION_SOURCE=()
# Options given with another value than the one apply stored ("--flag value (apply: old)").
OPTION_MISMATCH=()
# Test hook: which os-release file the distro gate reads. Faking it only does what
# --force-distro does anyway.
OS_RELEASE=${ORCH_OS_RELEASE:-/etc/os-release}

# Builtins only (no cat): --help may come before root_only_path, even as root.
usage() {
  local text
  IFS= read -r -d '' text <<'EOF' || true
Usage: provision-remote-vm.sh [mode] [options]

P0 preparation of an optional remote Linux host (a cloud VM or a personal server)
for agent-orchestrator: the MemAvailable/PSI recorder only (DESIGN §19.4 item 3,
§17.1, §17.2). Per-worker cgroup values (--cgroup) are a P1c entry check (§14 P1c).

Modes (default: apply, as root):
  --probe            read-only host report as key=value lines (no root, no changes)
  --check            verify the applied setup; PASS/FAIL lines, exit 1 on any FAIL
  --stop             stop orch-metrics-record.service
  --dry-run          print every action without doing it (apply or --stop)

Options:
  --start            after apply, start the 24 h recorder (default: off)
  --src DIR          directory that contains orch/ (default: <script dir>/../src)
  --python PATH      interpreter for the unit, Python >= 3.12 (default: /usr/bin/python3);
                     the unit runs the file it resolves to (apply again after a Python
                     upgrade of the distro)
  --record-name NAME record file /var/lib/orch-metrics/NAME.jsonl (default: p0-linux)
  --hours N          recording length in hours (default: 24)
  --interval N       seconds between samples (default: 5)
  --cgroup GLOB      worker cgroup glob under /sys/fs/cgroup, repeatable, not starting
                     with '-' (P1c entry check: needs worker units)
  --force-distro     go on although the host is not Ubuntu or Debian
  --root DIR         with --dry-run: also render files under DIR; with --check:
                     check the files rendered there (user and service checks skipped)
  --probe-user NAME  with --probe: report D-Bus session bus paths for NAME (repeatable;
                     default: the caller, $SUDO_USER and existing agy-w* accounts)
  --no-cli           with --probe: do not run `claude --version` / `agy --version`
  -h, --help         this help

apply stores its --python, --record-name, --hours, --interval and --cgroup values in
/opt/agent-orchestrator/apply-options; a later apply, --start and --check use them
unless given again, and print where each value came from. --check renders the expected
unit from them and gives a FAIL line for an option given with another value.

Exit codes: 0 ok, 1 failure, 2 usage, 3 not Linux, 4 not Ubuntu/Debian, 5 needs root.
EOF
  printf '%s' "$text"
}

say() { printf '%s\n' "$*"; }
warn() { printf 'WARNING: %s\n' "$*" >&2; }
die() {
  local code=$1
  shift
  printf 'ERROR: %s\n' "$*" >&2
  exit "$code"
}
usage_error() {
  printf 'ERROR: %s (see --help)\n' "$*" >&2
  exit "$EXIT_USAGE"
}

# ------------------------------------------------------------------ arguments

set_mode() {
  [ "$MODE" = apply ] || usage_error "use only one of --probe, --check, --stop"
  MODE=$1
}

set_opt() {
  case $1 in
    --root) STAGE_ROOT=$2 ;;
    --src) SRC=$2 SRC_GIVEN=1 ;;
    --python) PYTHON=$2 GIVEN[python]=1 ;;
    --record-name) RECORD_NAME=$2 GIVEN[record_name]=1 ;;
    --hours) HOURS=$2 GIVEN[hours]=1 ;;
    --interval) INTERVAL=$2 GIVEN[interval]=1 ;;
    --cgroup) CGROUPS+=("$2") GIVEN[cgroup]=1 ;;
    --probe-user) PROBE_USERS+=("$2") ;;
    *) usage_error "unknown option: $1" ;;
  esac
}

parse_args() {
  while [ $# -gt 0 ]; do
    case $1 in
      --probe) set_mode probe ;;
      --check) set_mode check ;;
      --stop) set_mode stop ;;
      --start) START=1 ;;
      --dry-run) DRY_RUN=1 ;;
      --force-distro) FORCE_DISTRO=1 ;;
      --no-cli) NO_CLI=1 ;;
      -h | --help)
        usage
        exit 0
        ;;
      --root | --src | --python | --record-name | --hours | --interval | --cgroup | --probe-user)
        [ $# -ge 2 ] || usage_error "$1 needs a value"
        set_opt "$1" "$2"
        shift
        ;;
      --*=*) set_opt "${1%%=*}" "${1#*=}" ;;
      *) usage_error "unknown argument: $1" ;;
    esac
    shift
  done
}

is_number() { [[ $1 =~ ^[0-9]+([.][0-9]+)?$ ]]; }
num_in() { awk -v v="$1" -v lo="$2" -v hi="$3" 'BEGIN { exit !(v >= lo && v <= hi) }'; }

validate_args() {
  if [ "$START" = 1 ] && [ "$MODE" != apply ]; then
    usage_error "--start goes with apply only"
  fi
  if [ "$DRY_RUN" = 1 ] && [ "$MODE" != apply ] && [ "$MODE" != stop ]; then
    usage_error "--dry-run goes with apply or --stop ($MODE changes nothing anyway)"
  fi
  if [ -n "$STAGE_ROOT" ]; then
    if ! { [ "$MODE" = apply ] && [ "$DRY_RUN" = 1 ]; } && [ "$MODE" != check ]; then
      usage_error "--root needs --dry-run (apply) or --check"
    fi
    [ -d "$STAGE_ROOT" ] || usage_error "--root $STAGE_ROOT is not a directory"
    STAGE_ROOT=$(cd -P -- "$STAGE_ROOT" && pwd)
    [ "$STAGE_ROOT" != / ] || usage_error "--root must not be /"
  fi
  if [ "${#PROBE_USERS[@]}" -gt 0 ] && [ "$MODE" != probe ]; then
    usage_error "--probe-user goes with --probe"
  fi
  if [ "$NO_CLI" = 1 ] && [ "$MODE" != probe ]; then
    usage_error "--no-cli goes with --probe"
  fi
  local u
  for u in "${PROBE_USERS[@]}"; do
    [[ $u =~ ^[a-z_][a-z0-9_-]{0,31}$ ]] || usage_error "bad --probe-user name: $u"
  done
  validate_values
}

validate_values() {
  local g
  # These values end up in ExecStart, so allow no spaces, quotes, % or $.
  [[ $PYTHON =~ $EXEC_PATH_RE ]] || usage_error "--python must be an absolute path without special characters"
  [[ $RECORD_NAME =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$ ]] || usage_error "bad --record-name: $RECORD_NAME"
  { is_number "$HOURS" && num_in "$HOURS" 0.001 168; } || usage_error "--hours must be a number in (0, 168]"
  { is_number "$INTERVAL" && num_in "$INTERVAL" 1 3600; } || usage_error "--interval must be a number in [1, 3600]"
  for g in "${CGROUPS[@]}"; do
    # Not starting with '-': the recorder's argparse would take it for an option.
    [[ $g =~ ^[A-Za-z0-9_.@*?][A-Za-z0-9_.@*?/-]*$ ]] || usage_error "bad --cgroup glob: $g"
    [[ $g != *..* ]] || usage_error "--cgroup must not contain '..': $g"
  done
}

# ------------------------------------------------- options apply used (HP-19)

opt_get() {
  case $1 in
    python) printf '%s' "$PYTHON" ;;
    record_name) printf '%s' "$RECORD_NAME" ;;
    hours) printf '%s' "$HOURS" ;;
    interval) printf '%s' "$INTERVAL" ;;
    cgroup) printf '%s' "${CGROUPS[*]}" ;;
  esac
}

opt_flag() { printf -- '--%s' "${1//_/-}"; }

declare -A STORED=()
STORED_CGROUPS=()
STORED_FROM=""

# Read the options file apply wrote (under --root when given). Values are checked again by
# validate_values before they reach ExecStart; nothing in the file is run. The file picks
# what the unit runs, so on the host it is read only while root alone can change it and
# the way to it (root_chain); otherwise this stops instead of falling back to defaults,
# which would hide the change. A rendered tree (--root) belongs to the caller: only its
# file type is checked.
load_stored_options() {
  local f line key value
  f=$(p "$OPTIONS_FILE")
  if [ ! -e "$f" ] && [ ! -L "$f" ]; then return 0; fi
  if [ -L "$f" ] || [ ! -f "$f" ]; then
    die "$EXIT_FAIL" "$OPTIONS_FILE is a symlink or not a regular file (apply writes a plain root 0644 file); check who made it, then remove it by hand"
  fi
  if [ -z "$STAGE_ROOT" ]; then
    root_chain f "$f"
    if [ -n "$CHAIN_PROBLEM" ]; then
      die "$EXIT_FAIL" "$OPTIONS_FILE not read: $CHAIN_PROBLEM. It and every directory above it must be root-owned and not group/world-writable (apply writes it root:root 0644); check who changed it, then fix or remove it by hand"
    fi
  fi
  STORED_FROM=$OPTIONS_FILE
  while IFS= read -r line || [ -n "$line" ]; do
    case $line in '' | '#'*) continue ;; esac
    key=${line%%=*}
    value=${line#*=}
    if [ "$key" = "$line" ]; then
      warn "$OPTIONS_FILE: line not understood (ignored): $line"
      continue
    fi
    case $key in
      python | record_name | hours | interval) STORED[$key]=$value ;;
      cgroup) STORED_CGROUPS+=("$value") ;;
      *) warn "$OPTIONS_FILE: unknown option $key (ignored)" ;;
    esac
  done <"$f"
}

# apply and --check, after preflight: a value not given on the command line is the one
# apply stored.
merge_stored_options() {
  local key have stored has
  load_stored_options
  for key in python record_name hours interval cgroup; do
    has=0
    if [ "$key" = cgroup ]; then
      stored="${STORED_CGROUPS[*]}"
      if [ -n "$STORED_FROM" ]; then has=1; fi
    else
      stored=${STORED[$key]-}
      if [ -n "${STORED[$key]+x}" ]; then has=1; fi
    fi
    have=$(opt_get "$key")
    if [ -n "${GIVEN[$key]:-}" ]; then
      OPTION_SOURCE[$key]="command line"
      if [ "$has" = 1 ] && [ "$have" != "$stored" ]; then
        OPTION_MISMATCH+=("$(opt_flag "$key") ${have:-(none)} (apply used: ${stored:-(none)})")
      fi
    elif [ "$has" = 1 ]; then
      case $key in
        python) PYTHON=$stored ;;
        record_name) RECORD_NAME=$stored ;;
        hours) HOURS=$stored ;;
        interval) INTERVAL=$stored ;;
        cgroup) CGROUPS=("${STORED_CGROUPS[@]}") ;;
      esac
      OPTION_SOURCE[$key]=$STORED_FROM
    else
      OPTION_SOURCE[$key]=default
    fi
  done
  validate_values
}

option_lines() {
  local key
  for key in python record_name hours interval cgroup; do
    printf 'option %s=%s (from %s)\n' "$(opt_flag "$key")" "$(opt_get "$key")" "${OPTION_SOURCE[$key]:-default}"
  done
}

options_text() {
  local g
  printf '# provision-remote-vm.sh: the unit options of the last apply (no secrets).\n'
  printf '# A later apply, --start and --check use them unless given again.\n'
  printf 'python=%s\nrecord_name=%s\nhours=%s\ninterval=%s\n' "$PYTHON" "$RECORD_NAME" "$HOURS" "$INTERVAL"
  for g in "${CGROUPS[@]}"; do printf 'cgroup=%s\n' "$g"; done
}

# -------------------------------------------------------------------- helpers

# Path on the target, or under the --root scratch tree.
p() { printf '%s%s' "$STAGE_ROOT" "$1"; }

# A shell variable, so finding out runs nothing from PATH.
is_root() { [ "$EUID" = 0 ]; }

# The one temporary file or directory this run has open (write_text, probe_cli). The
# EXIT trap removes it, so a failed chown or an interrupt leaves no .orch-provision.*
# file in /etc/systemd/system or /opt/agent-orchestrator and no temporary HOME behind.
OWN_TMP=""
drop_tmp() {
  if [ -n "$OWN_TMP" ]; then rm -rf -- "${OWN_TMP:?}"; fi
  OWN_TMP=""
}
trap drop_tmp EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

quote_cmd() {
  local out="" a
  for a in "$@"; do out+=" $(printf '%q' "$a")"; done
  printf '%s' "${out# }"
}

# Run a system command, or only print it under --dry-run.
run() {
  if [ "$DRY_RUN" = 1 ]; then
    say "DRY-RUN: $(quote_cmd "$@")"
  else
    say "+ $(quote_cmd "$@")"
    "$@"
  fi
}

sha256_stdin() {
  local out
  if command -v sha256sum >/dev/null 2>&1; then out=$(sha256sum); else out=$(shasum -a 256); fi
  printf '%s' "${out%% *}"
}
sha256_file() { sha256_stdin <"$1"; }
sha256_text() { printf '%s' "$1" | sha256_stdin; }

# GNU stat on the VM; BSD stat when a dry run is rendered on a Mac.
file_mode() { stat -c '%a' "$1" 2>/dev/null || stat -f '%Lp' "$1"; }
file_owner() { stat -c '%U:%G' "$1" 2>/dev/null || stat -f '%Su:%Sg' "$1"; }
# Owner uid and mode of the path itself, a symlink not followed ("0 755").
node_meta() { stat -c '%u %a' -- "$1" 2>/dev/null || stat -f '%u %Lp' -- "$1" 2>/dev/null; }

CHAIN_REAL=""
CHAIN_PROBLEM=""
# chain_node PATH [link]: fails with CHAIN_PROBLEM set unless PATH is root-owned and, but
# for a symlink (whose own mode means nothing), not group/other-writable.
chain_node() {
  local meta
  meta=$(node_meta "$1") || meta=""
  if ! [[ $meta =~ ^([0-9]+)\ ([0-7]+)$ ]]; then
    CHAIN_PROBLEM="$1 is missing or cannot be read"
    return 1
  fi
  if [ "${BASH_REMATCH[1]}" != 0 ]; then
    CHAIN_PROBLEM="$1 is not root-owned"
    return 1
  fi
  if [ "${2:-}" != link ] && (((8#${BASH_REMATCH[2]} & 8#022) != 0)); then
    CHAIN_PROBLEM="$1 is group/other-writable (mode ${BASH_REMATCH[2]})"
    return 1
  fi
}

# root_chain KIND PATH: whether root alone can change what PATH resolves to. PATH is
# resolved from / one name at a time, as the kernel does: every directory passed and every
# symlink followed must be root-owned, no directory may be group/other-writable, and the
# end must be root-owned, not group/other-writable and of KIND (x: a regular executable
# file, f: a regular file, d: a directory). Sets CHAIN_REAL to the resolved path and
# CHAIN_PROBLEM to the first problem (empty: root-only). It never runs the path it checks;
# it runs only stat (node_meta) and readlink, and when it checks PATH itself as root
# (root_only_path) those come from the system directories, not from the PATH checked.
root_chain() {
  local kind=$1 rest=$2 cur="" name node link hops=0
  CHAIN_REAL=""
  CHAIN_PROBLEM=""
  if [[ $rest != /* ]]; then
    CHAIN_PROBLEM="$2 is not an absolute path"
    return 0
  fi
  chain_node / || return 0
  while [ -n "$rest" ]; do
    name=${rest%%/*}
    if [ "$name" = "$rest" ]; then rest=""; else rest=${rest#*/}; fi
    case $name in
      '' | .) continue ;;
      ..)
        cur=${cur%/*}
        continue
        ;;
    esac
    node=$cur/$name
    if [ -L "$node" ]; then
      chain_node "$node" link || return 0
      hops=$((hops + 1))
      if [ "$hops" -gt 40 ] || ! link=$(readlink -- "$node"); then
        CHAIN_PROBLEM="$2: too many symlinks, or $node cannot be read"
        return 0
      fi
      if [[ $link == /* ]]; then cur=""; fi
      rest=$link${rest:+/$rest}
      continue
    fi
    chain_node "$node" || return 0
    if [ -n "$rest" ] && [ ! -d "$node" ]; then
      CHAIN_PROBLEM="$node is not a directory"
      return 0
    fi
    cur=$node
  done
  CHAIN_REAL=${cur:-/}
  case $kind in
    x) if [ ! -f "$CHAIN_REAL" ] || [ ! -x "$CHAIN_REAL" ]; then CHAIN_PROBLEM="$CHAIN_REAL is not a regular executable file"; fi ;;
    f) if [ ! -f "$CHAIN_REAL" ]; then CHAIN_PROBLEM="$CHAIN_REAL is not a regular file"; fi ;;
    d) if [ ! -d "$CHAIN_REAL" ]; then CHAIN_PROBLEM="$CHAIN_REAL is not a directory"; fi ;;
  esac
}

# As root, --probe looks its own helper commands (awk, env, timeout, systemctl, ...) up
# only in PATH directories that pass root_chain d, so nothing another account can change
# runs as root. The programs it reports on are still found on CALLER_PATH (probe_find)
# and run only when they pass root_chain x themselves (probe_runnable).
ROOT_PATH_DROPPED=none
root_only_path() {
  local dir keep="" dropped=""
  local -a dirs=()
  IFS=: read -r -a dirs <<<"$PATH"
  # The walk's own stat and readlink come from the system directories: a stat in a
  # directory being checked could otherwise call that directory root-owned.
  PATH=/usr/sbin:/usr/bin:/sbin:/bin
  for dir in "${dirs[@]}"; do
    root_chain d "$dir"
    if [ -z "$CHAIN_PROBLEM" ]; then
      keep+="${keep:+:}$dir"
    else
      dropped+="${dropped:+ }${dir:-(empty)}"
    fi
  done
  [ -n "$keep" ] || die "$EXIT_FAIL" "running as root, and no PATH directory is root-owned and not group/world-writable"
  PATH=$keep
  ROOT_PATH_DROPPED=${dropped:-none}
}

os_release_get() {
  local key=$1 line v
  [ -r "$OS_RELEASE" ] || return 0
  while IFS= read -r line || [ -n "$line" ]; do
    case $line in
      "$key="*)
        v=${line#*=}
        v=${v#[\"\']}
        v=${v%[\"\']}
        printf '%s' "$v"
        return 0
        ;;
    esac
  done <"$OS_RELEASE"
}

python_version() {
  [ -x "$1" ] || return 0
  "$1" -I -c 'import sys; print("%d.%d.%d" % sys.version_info[:3])' 2>/dev/null || true
}

version_ok() {
  local v=$1 major minor
  [[ $v =~ ^([0-9]+)\.([0-9]+) ]] || return 1
  major=${BASH_REMATCH[1]}
  minor=${BASH_REMATCH[2]}
  [ "$major" -gt 3 ] || { [ "$major" -eq 3 ] && [ "$minor" -ge "$MIN_PY_MINOR" ]; }
}

# The interpreter runs the recorder, so a worker must not be able to replace it (17.1).
# The unit runs the file --python resolves to, and only if root alone can change that
# file and the way to it (root_chain x), so retargeting a link later changes nothing that
# runs. A distro Python upgrade that moves the python3 link therefore needs apply again;
# --check reports the unit as different until then. Sets PYTHON_EXEC (the given path
# while there is a problem) and PYTHON_PROBLEM. Runs nothing: this script runs as root.
PYTHON_EXEC=""
PYTHON_PROBLEM=""
resolve_python() {
  PYTHON_EXEC=$PYTHON
  PYTHON_PROBLEM=""
  root_chain x "$PYTHON"
  if [ -n "$CHAIN_PROBLEM" ]; then
    PYTHON_PROBLEM="--python $PYTHON: $CHAIN_PROBLEM (the interpreter, every directory on the way to it and every symlink to it must be root-owned and not group/world-writable)"
  elif ! [[ $CHAIN_REAL =~ $EXEC_PATH_RE ]]; then
    PYTHON_PROBLEM="--python $PYTHON resolves to $CHAIN_REAL, which ExecStart must not hold (special characters)"
  else
    PYTHON_EXEC=$CHAIN_REAL
  fi
}

# After resolve_python: runs the interpreter only once its whole chain passed.
python_problem() {
  local v
  if [ -n "$PYTHON_PROBLEM" ]; then
    printf '%s' "$PYTHON_PROBLEM"
    return 0
  fi
  v=$(python_version "$PYTHON_EXEC")
  if [ -z "$v" ]; then
    printf '%s is missing or does not run' "$PYTHON_EXEC"
    return 0
  fi
  if ! version_ok "$v"; then
    printf '%s is Python %s; need >= 3.%s (use --python)' "$PYTHON_EXEC" "$v" "$MIN_PY_MINOR"
  fi
}

# A program --probe reports on, found as `command -v` would on the PATH the script was
# started with (CALLER_PATH), whatever PATH is now.
probe_find() {
  local dir
  local -a dirs=()
  IFS=: read -r -a dirs <<<"$CALLER_PATH"
  for dir in "${dirs[@]}"; do
    dir=${dir:-.}
    if [ -f "$dir/$1" ] && [ -x "$dir/$1" ]; then
      printf '%s/%s' "$dir" "$1"
      return 0
    fi
  done
}

# Whether --probe may run the program at $1: always for a normal user; as root only when
# root alone can change it and the way to it, else PROBE_SKIP says why not.
PROBE_SKIP=""
probe_runnable() {
  PROBE_SKIP=""
  is_root || return 0
  root_chain x "$1"
  if [ -n "$CHAIN_PROBLEM" ]; then
    PROBE_SKIP="skipped(root, $CHAIN_PROBLEM)"
    return 1
  fi
}

probe_python_version() {
  if ! probe_runnable "$1"; then
    printf '%s' "$PROBE_SKIP"
    return 0
  fi
  python_version "$1"
}

# ---------------------------------------------------------------- unit render

render_unit() { # after resolve_python
  local extra="" g
  # --cgroup=GLOB: the recorder's argparse never takes the glob for an option.
  for g in "${CGROUPS[@]}"; do extra+=" --cgroup=$g"; done
  cat <<EOF
# Managed by agent-orchestrator scripts/provision-remote-vm.sh (DESIGN 14 P0, 17.1, 17.2,
# 19.4 item 3). Do not edit: --check compares this file with the rendered copy.
# ExecStart names the interpreter --python resolved to at apply time; after a Python
# upgrade of the distro, apply again.
#
# Records host MemAvailable, PSI memory/cpu/io, OOM counters, CPU steal and the
# per-worker cgroup v2 values as the measuring account $METRICS_USER, which is not a
# worker account (17.1), so workers cannot forge the record.
#
# ProtectProc= is left at its default on purpose. The recorder reads only system-wide
# files (/proc/meminfo, /proc/pressure/*, /proc/vmstat, /proc/stat, /proc/loadavg) and
# cgroupfs, never /proc/<pid> of other users, so ProtectProc=invisible would add
# nothing here; it belongs on the worker services (17.1). ProcSubset=pid must never
# be set: it hides exactly the /proc files above.
# MemoryDenyWriteExecute= is not set: record.py imports ctypes (through mac.py) and
# some libffi builds need W+X pages. P0-CONFIRM: turn it on once the VM shows the
# recorder runs with it.

[Unit]
Description=agent-orchestrator P0 remote measurement recorder (MemAvailable, PSI, worker cgroups)
After=local-fs.target

[Service]
Type=simple
User=$METRICS_USER
Group=$METRICS_USER
WorkingDirectory=$STATE_DIR
Environment=PYTHONPATH=$CODE_DIR
Environment=PYTHONDONTWRITEBYTECODE=1
Environment=PYTHONUTF8=1
ExecStart=${PYTHON_EXEC:?resolve_python first} -s -P -m orch.measure.record linux --interval $INTERVAL --hours $HOURS --out $STATE_DIR/$RECORD_NAME.jsonl$extra
# One supervised 24 h run (14 P0). No automatic restart: a restart would append a
# second run to the same file without anyone noticing. --check reports "failed".
Restart=no
TimeoutStopSec=30
UMask=0077
# Keep the recorder alive through memory pressure: that is what it must record.
OOMScoreAdjust=-500
# record.py summarizes the whole file in memory at the end: about 190 MB for 24 h at
# 5 s with two worker cgroups (measured on a synthetic record). P0-CONFIRM on the VM.
MemoryMax=512M
TasksMax=16

NoNewPrivileges=yes
CapabilityBoundingSet=
AmbientCapabilities=
ProtectSystem=strict
ProtectHome=yes
ReadWritePaths=$STATE_DIR
PrivateTmp=yes
PrivateDevices=yes
PrivateNetwork=yes
IPAddressDeny=any
RestrictAddressFamilies=AF_UNIX
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
LockPersonality=yes
RemoveIPC=yes
SystemCallArchitectures=native
SystemCallFilter=@system-service
SystemCallErrorNumber=EPERM
EOF
}

UNIT_TEXT=""
unit_text() { UNIT_TEXT="$(render_unit)"$'\n'; }

# -------------------------------------------------------------------- preflight

preflight() { # $1: 1 if the mode needs root
  local kernel id
  kernel=$(uname -s)
  if [ "$kernel" != Linux ]; then
    if [ "$DRY_RUN" = 1 ] || [ -n "$STAGE_ROOT" ]; then
      say "NOTE: this host runs $kernel, not Linux; nothing here is changed."
    else
      die "$EXIT_NOT_LINUX" "this host runs $kernel. Apply, --check, --start and --stop need the Linux VM (Ubuntu or Debian); use --probe or --dry-run here."
    fi
  fi
  id=$(os_release_get ID)
  case $id in
    ubuntu | debian) ;;
    *)
      if [ "$FORCE_DISTRO" = 1 ]; then
        say "NOTE: distro '${id:-unknown}' is not Ubuntu or Debian; going on because of --force-distro."
      else
        die "$EXIT_DISTRO" "distro '${id:-unknown}' (from $OS_RELEASE) is not Ubuntu or Debian; pass --force-distro to go on anyway."
      fi
      ;;
  esac
  if [ "$1" = 1 ] && [ "$DRY_RUN" = 0 ] && [ -z "$STAGE_ROOT" ] && ! is_root; then
    die "$EXIT_NOT_ROOT" "run this as root (it was reviewed and approved first, DESIGN 19.4)."
  fi
}

# ----------------------------------------------------------------------- apply

collect_src() {
  local f name required
  if [ -z "$SRC" ]; then SRC=$SCRIPT_DIR/../src; fi
  [ -d "$SRC" ] || die "$EXIT_USAGE" "--src $SRC is not a directory (it must contain orch/)"
  SRC=$(cd -P -- "$SRC" && pwd)
  for f in "$SRC/orch" "$SRC/orch/measure"; do
    [ ! -L "$f" ] || die "$EXIT_FAIL" "refusing symlink in --src: $f"
    [ -d "$f" ] || die "$EXIT_FAIL" "--src has no $f"
  done
  f=$(find "$SRC/orch/measure" -maxdepth 1 -type l -print)
  [ -z "$f" ] || die "$EXIT_FAIL" "refusing symlinks in --src: $f"
  [ ! -L "$SRC/orch/__init__.py" ] || die "$EXIT_FAIL" "refusing symlink in --src: $SRC/orch/__init__.py"
  [ -f "$SRC/orch/__init__.py" ] || die "$EXIT_FAIL" "--src has no orch/__init__.py"
  SRC_FILES=(orch/__init__.py)
  while IFS= read -r f; do
    name=${f##*/}
    [[ $name =~ ^[A-Za-z0-9_]+\.py$ ]] || die "$EXIT_FAIL" "unexpected file name in --src: $f"
    SRC_FILES+=("orch/measure/$name")
  done < <(find "$SRC/orch/measure" -maxdepth 1 -type f -name '*.py' -print | LC_ALL=C sort)
  for required in orch/measure/__init__.py orch/measure/linux.py orch/measure/record.py; do
    [ -f "$SRC/$required" ] || die "$EXIT_FAIL" "--src has no $required"
  done
  say "source: $SRC (${#SRC_FILES[@]} files: orch/__init__.py, orch/measure/*.py)"
}

ensure_user() {
  local problems
  if id -u "$METRICS_USER" >/dev/null 2>&1; then
    say "account $METRICS_USER exists; checking it (existing accounts are never modified)"
    if [ "$DRY_RUN" = 0 ]; then
      problems=$(user_checks | grep '^FAIL' || true)
      if [ -n "$problems" ]; then
        printf '%s\n' "$problems" >&2
        die "$EXIT_FAIL" "existing account $METRICS_USER does not match the P0 contract; fix or remove it by hand"
      fi
    fi
    return 0
  fi
  if getent group "$METRICS_USER" >/dev/null 2>&1; then
    die "$EXIT_FAIL" "group $METRICS_USER exists without the account; refusing to reuse it"
  fi
  # --system: uid below 1000, password locked ("!"). No home, no login shell (17.1).
  run useradd --system --user-group --no-create-home --home-dir "$NO_HOME" \
    --shell "$NOLOGIN" --comment "agent-orchestrator metrics recorder (DESIGN 17.1)" "$METRICS_USER"
}

ensure_dir() { # path mode owner
  local path=$1 mode=$2 owner=$3 t same=0
  t=$(p "$path")
  [ ! -L "$t" ] || die "$EXIT_FAIL" "refusing symlink: $path"
  if [ -e "$t" ] && [ ! -d "$t" ]; then die "$EXIT_FAIL" "not a directory: $path"; fi
  if [ -d "$t" ] && [ "$(file_mode "$t")" = "${mode#0}" ]; then
    if [ -n "$STAGE_ROOT" ] || [ "$(file_owner "$t")" = "$owner" ]; then same=1; fi
  fi
  if [ "$same" = 1 ]; then
    say "unchanged: $path (dir $mode $owner)"
    return 0
  fi
  run install -d -m "$mode" -o "${owner%%:*}" -g "${owner#*:}" "$path"
  if [ "$DRY_RUN" = 1 ] && [ -n "$STAGE_ROOT" ]; then
    mkdir -p "$t"
    chmod "$mode" "$t"
  fi
}

install_file() { # src path mode owner
  local src=$1 path=$2 mode=$3 owner=$4 t
  t=$(p "$path")
  [ ! -L "$t" ] || die "$EXIT_FAIL" "refusing symlink: $path"
  if [ -f "$t" ] && cmp -s "$src" "$t" && [ "$(file_mode "$t")" = "${mode#0}" ]; then
    if [ -n "$STAGE_ROOT" ] || [ "$(file_owner "$t")" = "$owner" ]; then
      say "unchanged: $path"
      return 0
    fi
  fi
  run install -m "$mode" -o "${owner%%:*}" -g "${owner#*:}" "$src" "$path"
  say "  sha256 $(sha256_file "$src")"
  if [ "$DRY_RUN" = 1 ] && [ -n "$STAGE_ROOT" ]; then
    cp "$src" "$t"
    chmod "$mode" "$t"
  fi
}

WROTE=0
write_text() { # path mode owner content
  local path=$1 mode=$2 owner=$3 content=$4 t want have=""
  t=$(p "$path")
  WROTE=0
  [ ! -L "$t" ] || die "$EXIT_FAIL" "refusing symlink: $path"
  want=$(sha256_text "$content")
  if [ -f "$t" ]; then have=$(sha256_file "$t"); fi
  if [ "$have" = "$want" ] && [ "$(file_mode "$t")" = "${mode#0}" ]; then
    if [ -n "$STAGE_ROOT" ] || [ "$(file_owner "$t")" = "$owner" ]; then
      say "unchanged: $path (sha256 $want)"
      return 0
    fi
  fi
  WROTE=1
  if [ "$DRY_RUN" = 1 ]; then
    say "DRY-RUN: write $path (mode $mode, owner $owner, sha256 $want)"
    if [ -n "$STAGE_ROOT" ]; then
      mkdir -p "$(dirname "$t")"
      printf '%s' "$content" >"$t"
      chmod "$mode" "$t"
    fi
    return 0
  fi
  # Same directory, then rename: readers never see a half-written file. Until the
  # rename the temporary file is OWN_TMP, so a failure on the way removes it.
  OWN_TMP=$(mktemp "$(dirname "$path")/.orch-provision.XXXXXX")
  printf '%s' "$content" >"$OWN_TMP"
  chmod "$mode" "$OWN_TMP"
  chown "$owner" "$OWN_TMP"
  mv -f "$OWN_TMP" "$path"
  OWN_TMP=""
  say "wrote $path (mode $mode, owner $owner, sha256 $want)"
}

# Remove files in the code tree that the source no longer has (the tree is ours).
remove_stale() {
  local base path rel
  local -A keep=([orch]=1 [orch/measure]=1)
  for rel in "${SRC_FILES[@]}"; do keep[$rel]=1; done
  base=$(p "$CODE_DIR")
  [ -d "$base" ] || return 0
  while IFS= read -r -d '' path; do
    rel=${path#"$base"/}
    [ -z "${keep[$rel]:-}" ] || continue
    if [ -d "$path" ] && [ ! -L "$path" ]; then
      run rmdir "$CODE_DIR/$rel"
      if [ "$DRY_RUN" = 1 ] && [ -n "$STAGE_ROOT" ]; then rmdir "$path"; fi
    else
      run rm -f "$CODE_DIR/$rel"
      if [ "$DRY_RUN" = 1 ] && [ -n "$STAGE_ROOT" ]; then rm -f "$path"; fi
    fi
  done < <(find "$base" -mindepth 1 -depth -print0)
}

manifest_text() {
  local rel
  for rel in "${SRC_FILES[@]}"; do
    printf '%s  %s\n' "$(sha256_file "$SRC/$rel")" "$rel"
  done
}

install_code() {
  local rel d
  for d in "$CODE_ROOT" "$CODE_DIR" "$CODE_DIR/orch" "$CODE_DIR/orch/measure"; do
    ensure_dir "$d" 0755 root:root
  done
  for rel in "${SRC_FILES[@]}"; do
    install_file "$SRC/$rel" "$CODE_DIR/$rel" 0644 root:root
  done
  remove_stale
  write_text "$MANIFEST" 0644 root:root "$(manifest_text)"$'\n'
  CODE_CHANGED=$WROTE
}

CODE_CHANGED=0
UNIT_CHANGED=0
install_unit() {
  unit_text
  write_text "$UNIT_PATH" 0644 root:root "$UNIT_TEXT"
  UNIT_CHANGED=$WROTE
  if [ "$DRY_RUN" = 1 ] && [ "$UNIT_CHANGED" = 1 ]; then
    say "--- $UNIT_PATH (rendered)"
    printf '%s' "$UNIT_TEXT"
    say "--- end"
  fi
  if [ "$UNIT_CHANGED" = 1 ]; then run systemctl daemon-reload; fi
}

# The unit's ExecStart CLI, tried as the measuring account (no recording starts).
recorder_cli_ok() {
  (cd / && runuser -u "$METRICS_USER" -- env -i PYTHONPATH="$CODE_DIR" PYTHONDONTWRITEBYTECODE=1 \
    "$PYTHON_EXEC" -s -P -m orch.measure.record linux --help >/dev/null 2>&1)
}

service_active() {
  [ "$DRY_RUN" = 0 ] && command -v systemctl >/dev/null 2>&1 && systemctl is-active --quiet "$UNIT_NAME"
}

start_service() {
  local state
  if service_active; then
    say "$UNIT_NAME is already active; the record goes on (not restarted)"
    return 0
  fi
  if [ "$DRY_RUN" = 0 ] && command -v runuser >/dev/null 2>&1 && ! recorder_cli_ok; then
    die "$EXIT_FAIL" "'$PYTHON_EXEC -m orch.measure.record linux --help' fails as $METRICS_USER; not starting"
  fi
  run systemctl start "$UNIT_NAME"
  [ "$DRY_RUN" = 0 ] || return 0
  sleep 3
  state=$(systemctl is-active "$UNIT_NAME" || true)
  say "$UNIT_NAME: $state"
  [ "$state" = active ] || die "$EXIT_FAIL" "$UNIT_NAME did not stay up; see: journalctl -u $UNIT_NAME -n 50 --no-pager"
}

do_apply() {
  local problem
  preflight 1
  merge_stored_options
  collect_src
  resolve_python
  if [ "$(uname -s)" = Linux ]; then
    problem=$(python_problem)
    if [ -n "$problem" ]; then
      [ "$DRY_RUN" = 1 ] || die "$EXIT_FAIL" "$problem"
      warn "$problem"
    fi
  else
    say "NOTE: interpreter $PYTHON is not checked off Linux."
  fi
  say "== agent-orchestrator P0 remote VM preparation (DESIGN 19.4 item 3) =="
  option_lines
  if [ -z "$PYTHON_PROBLEM" ]; then
    say "interpreter: the unit runs $PYTHON_EXEC (what --python $PYTHON resolves to; apply again after a Python upgrade of the distro)"
  fi
  local m
  for m in "${OPTION_MISMATCH[@]}"; do
    say "NOTE: option $m; the unit and $OPTIONS_FILE change to the given value."
  done
  ensure_user
  install_code
  ensure_dir "$STATE_DIR" 0700 "$METRICS_USER:$METRICS_USER"
  install_unit
  write_text "$OPTIONS_FILE" 0644 root:root "$(options_text)"
  if { [ "$CODE_CHANGED" = 1 ] || [ "$UNIT_CHANGED" = 1 ]; } && service_active; then
    say "NOTICE: $UNIT_NAME is running the old code or unit; it was not restarted."
    say "        Run --stop, then --start, when the current record may end."
  fi
  if [ "$START" = 1 ]; then start_service; fi
  if [ "$DRY_RUN" = 1 ]; then
    say "dry run: nothing on this system was changed."
  else
    say "done. Verify with: $0 --check"
  fi
}

do_stop() {
  preflight 1
  if [ "$DRY_RUN" = 0 ] && [ ! -e "$UNIT_PATH" ]; then
    say "$UNIT_PATH is not installed; nothing to stop"
    return 0
  fi
  run systemctl stop "$UNIT_NAME"
}

# ----------------------------------------------------------------------- check

PASS_N=0
FAIL_N=0
report() { # PASS|FAIL|SKIP|INFO message
  case $1 in
    PASS) PASS_N=$((PASS_N + 1)) ;;
    FAIL) FAIL_N=$((FAIL_N + 1)) ;;
  esac
  printf '%s %s\n' "$1" "$2"
}

user_checks() {
  local entry uid home shell groups status out
  entry=$(getent passwd "$METRICS_USER" || true)
  if [ -z "$entry" ]; then
    report FAIL "account $METRICS_USER exists"
    return 0
  fi
  report PASS "account $METRICS_USER exists"
  IFS=: read -r _ _ uid _ _ home shell <<<"$entry"
  if [ "$uid" -gt 0 ] && [ "$uid" -lt 1000 ]; then
    report PASS "$METRICS_USER is a system account (uid $uid)"
  else
    report FAIL "$METRICS_USER uid $uid is not a system uid (1..999)"
  fi
  case $shell in
    /usr/sbin/nologin | /sbin/nologin | /bin/false | /usr/bin/false) report PASS "$METRICS_USER has no login shell ($shell)" ;;
    *) report FAIL "$METRICS_USER has a login shell: $shell" ;;
  esac
  if [ "$home" = "$NO_HOME" ] && [ ! -e "$NO_HOME" ]; then
    report PASS "$METRICS_USER has no home directory ($NO_HOME absent)"
  else
    report FAIL "$METRICS_USER home is $home (want $NO_HOME, absent)"
  fi
  groups=$(id -nG "$METRICS_USER" 2>/dev/null || true)
  if [ "$groups" = "$METRICS_USER" ]; then
    report PASS "$METRICS_USER is in no group but its own"
  else
    report FAIL "$METRICS_USER groups: $groups (want only $METRICS_USER)"
  fi
  status=$(LC_ALL=C passwd -S "$METRICS_USER" 2>/dev/null || true)
  read -r _ status _ <<<"$status"
  case $status in
    L | LK) report PASS "$METRICS_USER password is locked" ;;
    *) report FAIL "$METRICS_USER password status '${status:-unknown}' (want L)" ;;
  esac
  if command -v sudo >/dev/null 2>&1; then
    out=$(LC_ALL=C sudo -n -l -U "$METRICS_USER" 2>&1 || true)
    case $out in
      *"not allowed to run sudo"*) report PASS "$METRICS_USER has no sudo rights" ;;
      *) report FAIL "sudo -l -U $METRICS_USER lists rules" ;;
    esac
  else
    report PASS "$METRICS_USER has no sudo rights (sudo not installed)"
  fi
}

check_node() { # d|f path mode owner
  local kind=$1 path=$2 mode=$3 owner=$4 t got want
  t=$(p "$path")
  if [ -L "$t" ]; then
    report FAIL "$path is a symlink"
    return 0
  fi
  if { [ "$kind" = d ] && [ ! -d "$t" ]; } || { [ "$kind" = f ] && [ ! -f "$t" ]; }; then
    if [ "$kind" = d ]; then want=directory; else want="regular file"; fi
    report FAIL "$path is missing or not a $want"
    return 0
  fi
  got=$(file_mode "$t")
  want=${mode#0}
  if [ -z "$STAGE_ROOT" ]; then
    got="$got $(file_owner "$t")"
    want="$want $owner"
  fi
  if [ "$got" = "$want" ]; then
    report PASS "$path ($want)"
  else
    report FAIL "$path is $got, want $want"
  fi
}

check_code() {
  local d m line sum rel t n=0 bad=0 base path src_sum got want
  local -A listed=()
  for d in "$CODE_ROOT" "$CODE_DIR" "$CODE_DIR/orch" "$CODE_DIR/orch/measure"; do
    check_node d "$d" 0755 root:root
  done
  check_node f "$MANIFEST" 0644 root:root
  m=$(p "$MANIFEST")
  if [ ! -f "$m" ] || [ -L "$m" ]; then return 0; fi
  while IFS= read -r line || [ -n "$line" ]; do
    [ -n "$line" ] || continue
    sum=${line%%  *}
    rel=${line#*  }
    if ! [[ $sum =~ ^[0-9a-f]{64}$ && $rel =~ ^orch/(measure/)?[A-Za-z0-9_]+\.py$ ]]; then
      report FAIL "MANIFEST line not understood: $line"
      bad=1
      continue
    fi
    listed[$rel]=$sum
    n=$((n + 1))
    t=$(p "$CODE_DIR/$rel")
    if [ -L "$t" ] || [ ! -f "$t" ]; then
      report FAIL "$CODE_DIR/$rel is missing or not a regular file"
      bad=1
    elif [ "$(sha256_file "$t")" != "$sum" ]; then
      report FAIL "$CODE_DIR/$rel does not match MANIFEST.sha256"
      bad=1
    else
      got=$(file_mode "$t")
      want=644
      if [ -z "$STAGE_ROOT" ]; then
        got="$got $(file_owner "$t")"
        want="644 root:root"
      fi
      if [ "$got" != "$want" ]; then
        report FAIL "$CODE_DIR/$rel is $got, want $want"
        bad=1
      fi
    fi
  done <"$m"
  if [ "$bad" = 0 ] && [ "$n" -gt 0 ]; then
    report PASS "$n code files match MANIFEST.sha256 (regular files, 0644)"
  elif [ "$n" = 0 ]; then
    report FAIL "MANIFEST.sha256 lists no files"
  fi
  base=$(p "$CODE_DIR")
  if [ -d "$base" ]; then
    bad=0
    while IFS= read -r -d '' path; do
      rel=${path#"$base"/}
      case $rel in orch | orch/measure) continue ;; esac
      if [ -z "${listed[$rel]:-}" ]; then
        report FAIL "unexpected entry in $CODE_DIR: $rel"
        bad=1
      fi
    done < <(find "$base" -mindepth 1 -print0)
    if [ "$bad" = 0 ]; then report PASS "no unexpected entries in $CODE_DIR"; fi
  fi
  if [ "$SRC_GIVEN" = 1 ]; then
    collect_src >/dev/null
    bad=0
    for rel in "${SRC_FILES[@]}"; do
      src_sum=$(sha256_file "$SRC/$rel")
      if [ "${listed[$rel]:-}" != "$src_sum" ]; then
        report FAIL "installed $rel differs from --src (apply again)"
        bad=1
      fi
      unset "listed[$rel]"
    done
    for rel in "${!listed[@]}"; do
      report FAIL "installed $rel is not in --src (apply again)"
      bad=1
    done
    if [ "$bad" = 0 ]; then report PASS "installed code matches --src $SRC"; fi
  fi
}

check_unit() {
  local t want have
  check_node f "$UNIT_PATH" 0644 root:root
  t=$(p "$UNIT_PATH")
  if [ ! -f "$t" ] || [ -L "$t" ]; then return 0; fi
  unit_text
  want=$(sha256_text "$UNIT_TEXT")
  have=$(sha256_file "$t")
  if [ "$have" = "$want" ]; then
    report PASS "unit content matches the rendered unit (sha256 $want)"
  else
    report FAIL "unit content sha256 $have, want $want (edited, other options than apply used, or --python now resolves to another file: apply again)"
  fi
}

# Values of NAME in `systemctl show -p ExecStart --value` output on stdin, one per line.
# Each command shows as "{ path=... ; argv[]=... ; ignore_errors=no ; ... }".
exec_fields() { # NAME (with its "=")
  local line rest
  while IFS= read -r line; do
    while [[ $line == *"$1"* ]]; do
      rest=${line#*"$1"}
      printf '%s\n' "${rest%% ;*}"
      line=$rest
    done
  done
}

# Drop-ins change the unit without touching its file, which is all check_unit sees. One
# made for this service (in any orch-metrics-record.service.d, or in an orch- prefix
# directory) is a FAIL. The distro's drop-ins for every service (service.d) are INFO; the
# effective ExecStart, Environment and hardening values below catch what they change.
check_drop_ins() {
  local v f n=0
  local -a words=() paths=()
  v=$(systemctl show -p DropInPaths --value "$UNIT_NAME" 2>/dev/null || true)
  while read -r -a words; do paths+=("${words[@]}"); done <<<"$v"
  for f in "${paths[@]}"; do
    case $f in
      */service.d/*) report INFO "drop-in for every service: $f (effective values checked below)" ;;
      *)
        report FAIL "drop-in changes $UNIT_NAME: $f (remove it, then systemctl daemon-reload)"
        n=$((n + 1))
        ;;
    esac
  done
  if [ "$n" = 0 ]; then report PASS "no drop-in made for $UNIT_NAME"; fi
}

# The effective command and environment must be what apply writes (taken from the rendered
# unit), so neither a drop-in nor a stale unit can run another interpreter or code tree.
# P0-CONFIRM: the `systemctl show` spelling of ExecStart and Environment on the VM.
check_exec_env() {
  local line want_exec="" want_env="" v path argv
  unit_text
  while IFS= read -r line; do
    case $line in
      ExecStart=*) want_exec=${line#ExecStart=} ;;
      Environment=*) want_env+="${want_env:+ }${line#Environment=}" ;;
    esac
  done <<<"$UNIT_TEXT"
  v=$(systemctl show -p ExecStart --value "$UNIT_NAME" 2>/dev/null || true)
  path=$(exec_fields '{ path=' <<<"$v")
  argv=$(exec_fields 'argv[]=' <<<"$v")
  if [ "$path" = "${want_exec%% *}" ] && [ "$argv" = "$want_exec" ]; then
    report PASS "effective ExecStart is the rendered one"
  else
    report FAIL "effective ExecStart '${v//$'\n'/ | }', want path=${want_exec%% *} argv[]=$want_exec (see: systemctl cat $UNIT_NAME)"
  fi
  v=$(systemctl show -p Environment --value "$UNIT_NAME" 2>/dev/null || true)
  if [ "$v" = "$want_env" ]; then
    report PASS "effective Environment=$want_env"
  else
    report FAIL "effective Environment='$v', want '$want_env' (see: systemctl cat $UNIT_NAME)"
  fi
}

check_service() {
  local v prop want state out
  v=$(systemctl show -p LoadState --value "$UNIT_NAME" 2>/dev/null || true)
  if [ "$v" = loaded ]; then report PASS "$UNIT_NAME is loaded"; else report FAIL "$UNIT_NAME LoadState=$v"; fi
  v=$(systemctl show -p NeedDaemonReload --value "$UNIT_NAME" 2>/dev/null || true)
  if [ "$v" = no ]; then report PASS "systemd has the current unit file"; else report FAIL "NeedDaemonReload=$v (run apply again)"; fi
  check_drop_ins
  check_exec_env
  # Effective values: catches a systemd that ignored a key it does not know, and a drop-in
  # for every service that weakens one. EnvironmentFiles= and PassEnvironment= must stay
  # empty, or the environment holds more than Environment= shows; FragmentPath= is the
  # unit file apply wrote, not one of the same name in a directory systemd reads before
  # /etc/systemd/system (/etc/systemd/system.control, /run/systemd/transient). A file in
  # /run/systemd/system does not hide it: /etc comes first.
  # P0-CONFIRM: `systemctl show` spelling of these values on the VM's systemd.
  for prop in FragmentPath=$UNIT_PATH User=$METRICS_USER NoNewPrivileges=yes ProtectSystem=strict \
    ProtectHome=yes PrivateTmp=yes PrivateDevices=yes PrivateNetwork=yes CapabilityBoundingSet= \
    EnvironmentFiles= PassEnvironment=; do
    want=${prop#*=}
    v=$(systemctl show -p "${prop%%=*}" --value "$UNIT_NAME" 2>/dev/null || true)
    if [ "$v" = "$want" ]; then
      report PASS "effective $prop"
    else
      report FAIL "effective ${prop%%=*}='$v', want '$want'"
    fi
  done
  if command -v runuser >/dev/null 2>&1; then
    if recorder_cli_ok; then
      report PASS "recorder CLI 'orch.measure.record linux' runs as $METRICS_USER"
    else
      report FAIL "'$PYTHON_EXEC -m orch.measure.record linux --help' fails as $METRICS_USER"
    fi
  else
    report SKIP "runuser not found; recorder CLI not tried"
  fi
  state=$(systemctl is-active "$UNIT_NAME" 2>/dev/null || true)
  case $state in
    failed) report FAIL "$UNIT_NAME failed; see: journalctl -u $UNIT_NAME -n 50 --no-pager" ;;
    *) report INFO "$UNIT_NAME is ${state:-unknown} (--start starts it)" ;;
  esac
  out=$(find "$STATE_DIR" -maxdepth 1 -type f -name '*.jsonl' -printf '%f %s bytes, ' 2>/dev/null || true)
  report INFO "records in $STATE_DIR: ${out:-none}"
}

do_check() {
  local problem
  preflight 1
  merge_stored_options
  resolve_python
  say "== check: agent-orchestrator P0 remote VM setup =="
  if [ -n "$STAGE_ROOT" ]; then
    say "NOTE: checking the files rendered under $STAGE_ROOT; owners, account and service are not checked."
    report SKIP "account $METRICS_USER (rendered tree)"
    report SKIP "interpreter $PYTHON (rendered tree)"
  else
    user_checks
    problem=$(python_problem)
    if [ -z "$problem" ]; then
      report PASS "interpreter $PYTHON -> $PYTHON_EXEC is Python $(python_version "$PYTHON_EXEC"); it and every directory and symlink on the way are root-owned and not writable by others"
    else
      report FAIL "$problem"
    fi
  fi
  local line m
  while IFS= read -r line; do report INFO "$line"; done < <(option_lines)
  check_code
  check_node f "$OPTIONS_FILE" 0644 root:root
  for m in "${OPTION_MISMATCH[@]}"; do
    report FAIL "option $m: give apply's value, or apply again with the new one"
  done
  check_node d "$STATE_DIR" 0700 "$METRICS_USER:$METRICS_USER"
  check_unit
  if [ -n "$STAGE_ROOT" ]; then
    report SKIP "$UNIT_NAME state (rendered tree)"
  else
    check_service
  fi
  say "SUMMARY: $PASS_N passed, $FAIL_N failed"
  [ "$FAIL_N" = 0 ] || exit "$EXIT_FAIL"
}

# ----------------------------------------------------------------------- probe

kv() {
  local v=${2-}
  v=${v//[$'\t\r\n']/ }
  printf '%s=%s\n' "$1" "$v"
}
yn() { if "$@"; then printf yes; else printf no; fi; }
read_line() {
  local l=""
  { IFS= read -r l <"$1"; } 2>/dev/null || true
  printf '%s' "$l"
}
read_or() { if [ -r "$1" ]; then read_line "$1"; else printf '%s' "$2"; fi; }
first_line() { printf '%s' "${1%%$'\n'*}"; }
meminfo_kb() { if [ -r /proc/meminfo ]; then awk -v k="$1:" '$1 == k { v = $2 } END { print v }' /proc/meminfo; fi; }
has_timeout() { command -v timeout >/dev/null 2>&1; }

probe_os() {
  kv os.kernel_name "$(uname -s)"
  kv kernel.release "$(uname -r)"
  kv os.arch "$(uname -m)"
  local id
  id=$(os_release_get ID)
  kv os.release_file "$(yn [ -r "$OS_RELEASE" ])"
  kv os.id "${id:-unknown}"
  kv os.id_like "$(os_release_get ID_LIKE)"
  kv os.version_id "$(os_release_get VERSION_ID)"
  kv os.pretty_name "$(os_release_get PRETTY_NAME)"
  case $id in
    ubuntu | debian) kv os.supported yes ;;
    *) kv os.supported no ;;
  esac
  local virt=""
  if command -v systemd-detect-virt >/dev/null 2>&1; then virt=$(systemd-detect-virt 2>/dev/null || true); fi
  kv os.virtualization "${virt:-unknown}"
  kv cpu.online "$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo unknown)"
}

probe_cgroup_psi() {
  local fstype="" r line cmdline="" tok psi_args=""
  if [ -r /proc/self/mounts ]; then
    fstype=$(awk '$2 == "/sys/fs/cgroup" { t = $3 } END { print t }' /proc/self/mounts)
  fi
  kv cgroup.fs_type "${fstype:-absent}"
  kv cgroup.v2 "$(yn [ "$fstype" = cgroup2 ])"
  kv cgroup.controllers "$(read_or /sys/fs/cgroup/cgroup.controllers absent)"
  kv cgroup.system_slice_subtree_control "$(read_or /sys/fs/cgroup/system.slice/cgroup.subtree_control absent)"
  kv cgroup.memory_peak "$(yn [ -e /sys/fs/cgroup/system.slice/memory.peak ])"
  # The recorder runs as orch-metrics; worker service files must be readable by others.
  kv cgroup.service_files_readable "$(yn [ -r /sys/fs/cgroup/system.slice/memory.current ])"
  kv psi.cgroup_files "$(yn [ -r /sys/fs/cgroup/system.slice/memory.pressure ])"
  for r in memory cpu io; do
    line=$(read_line "/proc/pressure/$r")
    kv "psi.$r" "$(yn [ "${line#some }" != "$line" ])"
  done
  kv psi.cpu_full "$(yn grep -q '^full ' /proc/pressure/cpu 2>/dev/null)"
  cmdline=$(read_line /proc/cmdline)
  for tok in $cmdline; do
    case $tok in psi=*) psi_args+="$tok " ;; esac
  done
  psi_args=${psi_args% }
  kv kernel.cmdline_psi "${psi_args:-none}"
}

probe_memory() {
  local total avail swap swapfree df_out avail_kb="" line
  total=$(meminfo_kb MemTotal)
  avail=$(meminfo_kb MemAvailable)
  swap=$(meminfo_kb SwapTotal)
  swapfree=$(meminfo_kb SwapFree)
  kv mem.total_kb "${total:-unknown}"
  kv mem.available_kb "${avail:-unknown}"
  kv swap.total_kb "${swap:-unknown}"
  kv swap.free_kb "${swapfree:-unknown}"
  kv swap.present "$(yn [ "${swap:-0}" -gt 0 ])"
  kv vmstat.oom_kill "$(yn grep -q '^oom_kill ' /proc/vmstat 2>/dev/null)"
  line=$(read_line /proc/stat)
  # cpu user nice system idle iowait irq softirq steal ...: steal is the 9th field.
  kv cpu.steal_field "$(yn awk '{ exit !(NF >= 9) }' <<<"$line")"
  df_out=$(df -Pk /var/lib 2>/dev/null || true)
  if [ -n "$df_out" ]; then avail_kb=$(awk 'NR == 2 { print $4 }' <<<"$df_out"); fi
  kv disk.var_lib_avail_kb "${avail_kb:-unknown}"
}

probe_python() {
  local v sys_py
  v=$(probe_python_version "$PYTHON")
  kv python3.unit_interpreter "$PYTHON"
  kv python3.unit_version "${v:-absent}"
  kv python3.unit_ok "$(yn version_ok "${v:-0.0}")"
  sys_py=$(probe_find python3)
  v=""
  if [ -n "$sys_py" ]; then v=$(probe_python_version "$sys_py"); fi
  kv python3.path "${sys_py:-absent}"
  kv python3.version "${v:-absent}"
  kv python3.ok "$(yn version_ok "${v:-0.0}")"
}

probe_systemd() {
  local out="" ver=""
  if command -v systemctl >/dev/null 2>&1; then out=$(systemctl --version 2>/dev/null || true); fi
  if [ -n "$out" ]; then
    read -r _ ver _ <<<"$(first_line "$out")"
  fi
  kv systemd.version "${ver:-absent}"
  kv systemd.pid1 "$(yn [ "$(read_line /proc/1/comm)" = systemd ])"
}

probe_userns() {
  local profiles="" f out
  kv userns.unprivileged_userns_clone "$(read_or /proc/sys/kernel/unprivileged_userns_clone absent)"
  kv userns.max_user_namespaces "$(read_or /proc/sys/user/max_user_namespaces absent)"
  kv apparmor.enabled "$(read_or /sys/module/apparmor/parameters/enabled absent)"
  kv apparmor.restrict_unprivileged_userns "$(read_or /proc/sys/kernel/apparmor_restrict_unprivileged_userns absent)"
  for f in /etc/apparmor.d/*bwrap*; do
    if [ -e "$f" ]; then profiles+="${f##*/},"; fi
  done
  profiles=${profiles%,}
  kv apparmor.bwrap_profiles "${profiles:-none}"
  # A real try tells more than the sysctls; as root it would prove nothing.
  if is_root; then
    kv userns.unshare_test "skipped(root)"
  elif command -v unshare >/dev/null 2>&1 && has_timeout; then
    if out=$(timeout 10 unshare --user --map-root-user true 2>&1); then
      kv userns.unshare_test ok
    else
      kv userns.unshare_test "failed: $(first_line "$out")"
    fi
  else
    kv userns.unshare_test absent
  fi
}

# As root, a program another account could change is reported, never run (probe_runnable).
probe_tools() {
  local path out ver
  path=$(probe_find bwrap)
  kv bwrap.path "${path:-absent}"
  ver=""
  if [ -z "$path" ]; then
    :
  elif probe_runnable "$path"; then
    ver=$(first_line "$("$path" --version 2>&1 || true)")
  else
    ver=$PROBE_SKIP
  fi
  kv bwrap.version "${ver:-absent}"
  if [ -z "$path" ]; then
    kv bwrap.works absent
  elif is_root; then
    kv bwrap.works "skipped(root)"
  elif has_timeout; then
    if out=$(timeout 10 bwrap --ro-bind / / --unshare-net true 2>&1); then
      kv bwrap.works yes
    else
      kv bwrap.works "no: $(first_line "$out")"
    fi
  else
    kv bwrap.works "skipped(no timeout command)"
  fi
  path=$(probe_find socat)
  kv socat.path "${path:-absent}"
  ver=""
  if [ -z "$path" ]; then
    :
  elif probe_runnable "$path"; then
    ver=$("$path" -V 2>/dev/null | awk '/socat version/ { v = $0 } END { print v }' || true)
  else
    ver=$PROBE_SKIP
  fi
  kv socat.version "${ver:-absent}"
  path=$(probe_find git)
  kv git.path "${path:-absent}"
}

# peercheck.PS_ARGV must run unchanged on the VM's procps-ng (peercheck P0-CONFIRM).
probe_ps() {
  local out="" rc=0 ver="" total bad self rep neg1 pid1
  kv ps.argv "ps -A -ww -o pid=,ppid=,pgid=,tpgid=,uid=,tty=,ucomm=,pid=,args="
  out=$(env -i PATH=/bin:/usr/bin LC_ALL=C ps -A -ww -o pid=,ppid=,pgid=,tpgid=,uid=,tty=,ucomm=,pid=,args= 2>&1 </dev/null) || rc=$?
  ver=$(env -i PATH=/bin:/usr/bin LC_ALL=C ps --version 2>/dev/null </dev/null) || ver=""
  kv ps.version "${ver:-unknown}"
  kv ps.exit "$rc"
  if [ "$rc" != 0 ] || [ -z "$out" ]; then
    kv ps.format_ok no
    kv ps.error "$(first_line "$out")"
    return 0
  fi
  total=$(awk 'END { print NR }' <<<"$out")
  # Same head as peercheck._HEAD_RE: pid ppid pgid tpgid uid tty ucomm...
  bad=$(awk '$0 !~ /^[[:space:]]*[0-9]+[[:space:]]+[0-9]+[[:space:]]+[0-9]+[[:space:]]+-?[0-9]+[[:space:]]+[0-9]+[[:space:]]+[^[:space:]]+[[:space:]]/ { n++ } END { print n + 0 }' <<<"$out")
  self=$(awk -v p="$$" '$1 == p && !f { print; f = 1 }' <<<"$out")
  rep=$(awk -v p="$$" '{ for (i = 8; i <= NF; i++) if ($i == p) { r = "yes"; break } } END { print r ? r : "no" }' <<<"$self")
  neg1=$(awk '$4 == "-1" { n++ } END { print n + 0 }' <<<"$out")
  pid1=$(awk '$1 == "1" && !f { print $1, $2, $3, $4, $5, $6, $7; f = 1 }' <<<"$out")
  kv ps.rows "$total"
  kv ps.bad_rows "$bad"
  kv ps.self_found "$(yn [ -n "$self" ])"
  kv ps.self_pid_repeat "$rep"
  kv ps.tpgid_minus1_rows "$neg1"
  kv ps.pid1_head "$pid1"
  if [ "$bad" = 0 ] && [ -n "$self" ] && [ "$rep" = yes ]; then kv ps.format_ok yes; else kv ps.format_ok no; fi
}

# §19.4 item 3 (P0): agy must store its token in a file, not a keyring reached over
# a session bus. D-Bus clients find /run/user/<uid>/bus even without
# DBUS_SESSION_BUS_ADDRESS, so report the paths. Token files are never read.
probe_dbus() {
  local u key uid self_user
  local -A seen=()
  local users=()
  if [ "${#PROBE_USERS[@]}" -gt 0 ]; then
    users=("${PROBE_USERS[@]}")
  else
    self_user=$(id -un)
    users+=("$self_user")
    if [ -n "${SUDO_USER:-}" ]; then users+=("$SUDO_USER"); fi
    if command -v getent >/dev/null 2>&1; then
      while IFS=: read -r u _; do
        case $u in agy-w[0-9]*) users+=("$u") ;; esac
      done < <(getent passwd || true)
    fi
  fi
  kv dbus.session_env_set "$(yn [ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ])"
  if [ -e /usr/lib/systemd/user/dbus.socket ] || [ -e /lib/systemd/user/dbus.socket ]; then
    kv dbus.user_session_unit yes
  else
    kv dbus.user_session_unit no
  fi
  u=$(probe_find gnome-keyring-daemon)
  kv keyring.gnome_keyring_daemon "${u:-absent}"
  for u in "${users[@]}"; do
    if [ -n "${seen[$u]:-}" ]; then continue; fi
    seen[$u]=1
    key=${u,,}
    key=${key//[^a-z0-9_-]/_}
    if ! uid=$(id -u "$u" 2>/dev/null); then
      kv "dbus.$key.exists" no
      continue
    fi
    kv "dbus.$key.exists" yes
    kv "dbus.$key.uid" "$uid"
    kv "dbus.$key.run_user_dir" "$(yn [ -d "/run/user/$uid" ])"
    kv "dbus.$key.bus_socket" "$(yn [ -S "/run/user/$uid/bus" ])"
    kv "dbus.$key.linger" "$(yn [ -e "/var/lib/systemd/linger/$u" ])"
  done
}

# `--version` only (user rule): run in an empty temporary HOME so no login or
# config of the caller is touched. As root, only a CLI that root alone can change runs.
probe_cli() {
  local name=$1 path out
  path=$(probe_find "$name")
  kv "cli.$name.path" "${path:-absent}"
  if [ -z "$path" ]; then
    kv "cli.$name.version" absent
  elif [ "$NO_CLI" = 1 ]; then
    kv "cli.$name.version" "skipped(--no-cli)"
  elif ! probe_runnable "$path"; then
    kv "cli.$name.version" "$PROBE_SKIP"
  elif ! has_timeout; then
    kv "cli.$name.version" "skipped(no timeout command)"
  else
    OWN_TMP=$(mktemp -d)
    if ! out=$(cd "$OWN_TMP" && env -i PATH="$PATH" HOME="$OWN_TMP" LC_ALL=C timeout 10 "$path" --version 2>&1 </dev/null); then
      out="failed: $out"
    fi
    drop_tmp
    kv "cli.$name.version" "$(first_line "$out")"
  fi
}

probe_orch() {
  local state=""
  if id -u "$METRICS_USER" >/dev/null 2>&1; then kv orch_metrics.account present; else kv orch_metrics.account absent; fi
  kv orch_metrics.unit_file "$(yn [ -e "$UNIT_PATH" ])"
  if command -v systemctl >/dev/null 2>&1; then state=$(systemctl is-active "$UNIT_NAME" 2>/dev/null || true); fi
  kv orch_metrics.service_state "${state:-unknown}"
}

do_probe() {
  local self_sum
  self_sum=$(sha256_file "${BASH_SOURCE[0]}")
  kv probe.version 1
  kv probe.script_sha256 "$self_sum"
  kv probe.as_root "$(yn is_root)"
  if is_root; then kv probe.root_path_dropped "$ROOT_PATH_DROPPED"; fi
  probe_os
  probe_cgroup_psi
  probe_memory
  probe_python
  probe_systemd
  probe_userns
  probe_tools
  probe_ps
  probe_dbus
  probe_cli claude
  probe_cli agy
  probe_orch
}

# ------------------------------------------------------------------------ main

main() {
  parse_args "$@"
  # Up to here only builtins ran; validate_args already runs awk from PATH.
  if [ "$MODE" = probe ] && is_root; then root_only_path; fi
  validate_args
  case $MODE in
    probe) do_probe ;;
    check) do_check ;;
    stop) do_stop ;;
    apply) do_apply ;;
  esac
}

main "$@"
