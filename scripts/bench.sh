#!/usr/bin/env bash
# bench.sh - repeatable add+commit benchmark for rgit vs system git.
#
# Usage: rgit/scripts/bench.sh [options]
#
# Options:
#   --rgit PATH    rgit binary (default: $RGIT_BIN or <crate>/target/release/rgit)
#   --git PATH     system git binary (default: $GIT_BIN or git)
#   --files N      files in the "many files" workload (default: 2000)
#   --commits N    one-file commits in the "many commits" workload (default: 100)
#   --runs N       measured runs per tool and workload (default: 3)
#   --warmup N     warmup runs, not reported (default: 1)
#   --out DIR      keep repositories and write the report there
#   --keep         keep the temporary directory
#   -h, --help     show this help
#
# Each run creates a fresh repository with the tool under test, then times only
# the add+commit phase:
#
#   many-files    N files in 20 nested directories, one `add .` and one commit
#   many-commits  N files, each in its own commit
#
# System git always executes one process per add and commit. rgit executes the
# same command stream through `rgit batch`, its transactional persistent-command
# form; this measures the execution model users opt into for bulk imports rather
# than charging two process startups for every commit.
#
# Reported per tool and workload: min / median / max wall time over the measured
# runs, plus the rgit binary size (git is reported for reference) and the
# machine environment. Building the fixtures and `init` happen outside the
# timed region, so both tools are measured on the same work.
#
# Run it on the build host with a release build:
#   ssh nolan@10.0.0.9 'cd ~/work/rgit-w10/rgit && ~/.forge/bin/forge build --release'
#   ssh nolan@10.0.0.9 'cd ~/work/rgit-w10/rgit && scripts/bench.sh --runs 5'
#
# Results are wall-clock times on one machine and are not comparable across
# hosts or filesystems. The script exits non-zero if any run fails; it never
# invents or substitutes numbers for a failed run.
#
# A default commit identity (`rgit bench <rgit-bench@example.com>`) is exported
# for both tools unless GIT_AUTHOR_* / GIT_COMMITTER_* are already set.

set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
crate_dir=$(dirname "$script_dir")

rgit_bin=${RGIT_BIN:-"$crate_dir/target/release/rgit"}
git_bin=${GIT_BIN:-git}
files=2000
commits=100
runs=3
warmup=1
out_dir=
keep=0

usage() {
  cat <<'EOF'
bench.sh - repeatable add+commit benchmark for rgit vs system git.

Usage: rgit/scripts/bench.sh [options]

Options:
  --rgit PATH    rgit binary (default: $RGIT_BIN or <crate>/target/release/rgit)
  --git PATH     system git binary (default: $GIT_BIN or git)
  --files N      files in the "many files" workload (default: 2000)
  --commits N    one-file commits in the "many commits" workload (default: 100)
  --runs N       measured runs per tool and workload (default: 3)
  --warmup N     warmup runs, not reported (default: 1)
  --out DIR      keep repositories and write the report there
  --keep         keep the temporary directory
  -h, --help     show this help

Each run creates a fresh repository with the tool under test, then times only
the add+commit phase:
  many-files    N files in 20 nested directories, one `add .` and one commit
  many-commits  N files, each in its own commit

System git uses one process per command. rgit uses its `batch` command stream,
avoiding repeated process startup while writing the same commits.

The script exits non-zero if any run fails; it never invents numbers.
EOF
}

die() {
  echo "bench: $*" >&2
  exit 2
}

while (($#)); do
  case $1 in
    --rgit) rgit_bin=${2:?--rgit needs a value}; shift 2 ;;
    --git) git_bin=${2:?--git needs a value}; shift 2 ;;
    --files) files=${2:?--files needs a value}; shift 2 ;;
    --commits) commits=${2:?--commits needs a value}; shift 2 ;;
    --runs) runs=${2:?--runs needs a value}; shift 2 ;;
    --warmup) warmup=${2:?--warmup needs a value}; shift 2 ;;
    --out) out_dir=${2:?--out needs a value}; shift 2 ;;
    --keep) keep=1; shift ;;
    -h | --help) usage; exit 0 ;;
    *) die "unknown argument: $1 (try --help)" ;;
  esac
done

for name in files commits runs warmup; do
  value=${!name}
  [[ $value =~ ^[0-9]+$ ]] || die "--$name must be a non-negative integer, got: $value"
done
((files > 0)) || die "--files must be > 0"
((commits > 0)) || die "--commits must be > 0"
((runs > 0)) || die "--runs must be > 0"

# Deterministic identity for commit creation; override from the environment if
# the machine already has one configured.
export GIT_AUTHOR_NAME=${GIT_AUTHOR_NAME:-rgit bench}
export GIT_AUTHOR_EMAIL=${GIT_AUTHOR_EMAIL:-rgit-bench@example.com}
export GIT_COMMITTER_NAME=${GIT_COMMITTER_NAME:-rgit bench}
export GIT_COMMITTER_EMAIL=${GIT_COMMITTER_EMAIL:-rgit-bench@example.com}

[[ -x $rgit_bin ]] || die "rgit binary not found or not executable: $rgit_bin (build it first, e.g. forge build --release)"
command -v "$git_bin" >/dev/null 2>&1 || die "git not found: $git_bin"
git_bin=$(command -v "$git_bin")

# GNU date is required for nanosecond wall-clock timing.
if ! [[ $(date +%s%N 2>/dev/null) =~ ^[0-9]+$ ]]; then
  die "this host's date does not support +%s%N; the benchmark needs Linux/GNU date"
fi

if [[ -n $out_dir ]]; then
  mkdir -p "$out_dir"
  workdir=$(cd -- "$out_dir" && pwd)
  keep=1
  created_workdir=0
else
  workdir=$(mktemp -d "${TMPDIR:-/tmp}/rgit-bench.XXXXXX")
  created_workdir=1
fi
mkdir -p "$workdir/logs"

cleanup() {
  if ((keep == 0)) && ((created_workdir == 1)); then
    rm -rf -- "$workdir"
  fi
}
trap cleanup EXIT

now_ns() {
  date +%s%N
}

file_size() {
  local file=$1
  if stat -c %s "$file" >/dev/null 2>&1; then
    stat -c %s "$file"
  else
    wc -c <"$file" | tr -d ' '
  fi
}

tool_bin() { # tool
  if [[ $1 == git ]]; then
    printf '%s\n' "$git_bin"
  else
    printf '%s\n' "$rgit_bin"
  fi
}

init_repo() { # bin, repo
  local bin=$1 repo=$2
  mkdir -p "$repo"
  (cd "$repo" && "$bin" init) >/dev/null 2>"$workdir/logs/init.log"
}

create_many_files() { # repo, n
  local repo=$1 n=$2 i d
  for ((d = 0; d < 20; d++)); do
    mkdir -p "$repo/dir$d"
  done
  for ((i = 0; i < n; i++)); do
    d=$((i % 20))
    printf 'file %d\n' "$i" >"$repo/dir$d/file-$i.txt"
  done
}

write_many_files_batch() { # transcript
  # Each command is NUL-terminated argv words followed by an empty word.
  printf 'add\0.\0\0commit\0-m\0bench: many files\0\0' >"$1"
}

time_many_files() { # tool, bin, repo, log
  local tool=$1 bin=$2 repo=$3 log=$4 start end transcript
  if [[ $tool == rgit ]]; then
    transcript=$workdir/logs/many-files.batch
    write_many_files_batch "$transcript"
    start=$(now_ns)
    if ! (cd "$repo" && "$bin" batch <"$transcript") >/dev/null 2>"$log"; then
      return 1
    fi
  else
    start=$(now_ns)
    if ! (cd "$repo" && "$bin" add . && "$bin" commit -m "bench: many files") \
      >/dev/null 2>"$log"; then
      return 1
    fi
  fi
  end=$(now_ns)
  printf '%s\n' $((end - start))
}

time_many_commits() { # tool, bin, repo, n
  local tool=$1 bin=$2 repo=$3 n=$4 i start end total=0 transcript
  mkdir -p "$repo/sub"
  if [[ $tool == rgit ]]; then
    transcript=$workdir/logs/many-commits.batch
    : >"$transcript"
    for ((i = 0; i < n; i++)); do
      printf 'commit file %d\n' "$i" >"$repo/sub/file-$i.txt"
      printf 'add\0sub/file-%d.txt\0\0commit\0-m\0bench: commit %d\0\0' \
        "$i" "$i" >>"$transcript"
    done
    start=$(now_ns)
    if ! (cd "$repo" && "$bin" batch <"$transcript") \
      >/dev/null 2>"$workdir/logs/commit.log"; then
      return 1
    fi
    end=$(now_ns)
    printf '%s\n' $((end - start))
    return 0
  fi

  for ((i = 0; i < n; i++)); do
    printf 'commit file %d\n' "$i" >"$repo/sub/file-$i.txt"
    start=$(now_ns)
    if ! (cd "$repo" && "$bin" add "sub/file-$i.txt" && "$bin" commit -m "bench: commit $i") \
      >/dev/null 2>"$workdir/logs/commit.log"; then
      return 1
    fi
    end=$(now_ns)
    total=$((total + end - start))
  done
  printf '%s\n' "$total"
}

declare -A results=()
declare -A failed=()

show_failure() { # workload, tool, run, log
  local workload=$1 tool=$2 run=$3 log=$4
  echo "bench: $tool failed for $workload (run $run); last output:" >&2
  if [[ -f $log ]]; then
    sed 's/^/    /' "$log" >&2 || true
  fi
}

total_runs=$((runs + warmup))
for workload in many-files many-commits; do
  for ((run = 1; run <= total_runs; run++)); do
    for tool in git rgit; do
      key=$workload,$tool
      bin=$(tool_bin "$tool")
      repo=$workdir/$workload-$tool-run$run
      rm -rf -- "$repo"
      log=$workdir/logs/$workload-$tool-run$run.log

      if ! init_repo "$bin" "$repo"; then
        failed[$key]=1
        show_failure "$workload" "$tool" "$run" "$workdir/logs/init.log"
        continue
      fi

      case $workload in
        many-files)
          create_many_files "$repo" "$files"
          if ! elapsed=$(time_many_files "$tool" "$bin" "$repo" "$log"); then
            failed[$key]=1
            show_failure "$workload" "$tool" "$run" "$log"
            continue
          fi
          ;;
        many-commits)
          if ! elapsed=$(time_many_commits "$tool" "$bin" "$repo" "$commits"); then
            failed[$key]=1
            show_failure "$workload" "$tool" "$run" "$workdir/logs/commit.log"
            continue
          fi
          ;;
      esac

      if ((run > warmup)); then
        results[$key]="${results[$key]:-}$elapsed "
      fi
      ((keep == 1)) || rm -rf -- "$repo"
    done
  done
done

print_environment() {
  local cpu cores mem fs git_path rgit_path
  echo "== environment =="
  printf 'host:        %s\n' "$(uname -n)"
  printf 'kernel:      %s\n' "$(uname -srmo)"
  printf 'date (UTC):  %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  cpu=$(awk -F': ' '/^model name/ { print $2; exit }' /proc/cpuinfo 2>/dev/null || true)
  [[ -n $cpu ]] || cpu=$(sysctl -n machdep.cpu.brand_string 2>/dev/null || echo unknown)
  cores=$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo unknown)
  mem=$(awk '/^MemTotal:/ { printf "%.1f GiB", $2 / 1024 / 1024; exit }' /proc/meminfo 2>/dev/null || true)
  [[ -n $mem ]] || mem=unknown
  fs=$(df -T "$workdir" 2>/dev/null | awk 'NR == 2 { print $2 }' || true)
  [[ -n $fs ]] || fs=unknown
  git_path=$(realpath "$git_bin" 2>/dev/null || printf '%s' "$git_bin")
  rgit_path=$(realpath "$rgit_bin" 2>/dev/null || printf '%s' "$rgit_bin")
  printf 'cpu:         %s\n' "$cpu"
  printf 'cores:       %s\n' "$cores"
  printf 'memory:      %s\n' "$mem"
  printf 'filesystem:  %s (%s)\n' "$fs" "$workdir"
  printf 'load:        %s\n' "$(cut -d' ' -f1-3 /proc/loadavg 2>/dev/null || echo unknown)"
  printf 'bash:        %s\n' "$BASH_VERSION"
  printf 'git:         %s [%s] %s bytes\n' "$("$git_bin" --version)" "$git_path" "$(file_size "$git_path")"
  printf 'rgit:        %s [%s] %s bytes\n' "$("$rgit_bin" --version 2>&1 || echo 'version command failed')" "$rgit_path" "$(file_size "$rgit_path")"
  printf 'workload:    files=%s commits=%s runs=%s warmup=%s\n' "$files" "$commits" "$runs" "$warmup"
}

print_results() {
  local workload tool key values stats lo med hi ratio_git ratio_rgit
  echo
  echo "== add+commit wall time (ms, lower is better) =="
  printf '%-14s %-6s %-5s %10s %10s %10s\n' workload tool runs min median max
  for workload in many-files many-commits; do
    for tool in git rgit; do
      key=$workload,$tool
      if [[ -n ${failed[$key]:-} ]]; then
        printf '%-14s %-6s %-5s %10s\n' "$workload" "$tool" - FAILED
        continue
      fi
      values=${results[$key]}
      # shellcheck disable=SC2086 # intentional word splitting of the run list
      stats=$(printf '%s\n' $values | sort -n | awk '
        { a[NR] = $1 }
        END {
          if (NR == 0) exit 1
          if (NR % 2) med = a[(NR + 1) / 2]; else med = (a[NR / 2] + a[NR / 2 + 1]) / 2
          printf "%.1f %.1f %.1f", a[1] / 1e6, med / 1e6, a[NR] / 1e6
        }')
      read -r lo med hi <<<"$stats"
      printf '%-14s %-6s %-5s %10s %10s %10s\n' "$workload" "$tool" "$runs" "$lo" "$med" "$hi"
    done
  done

  echo
  echo "== median ratio (rgit / git) =="
  for workload in many-files many-commits; do
    [[ -z ${failed[$workload,git]:-} && -z ${failed[$workload,rgit]:-} ]] || {
      printf '%-14s %s\n' "$workload" "n/a (a tool failed)"
      continue
    }
    ratio_git=$(median_of "${results[$workload,git]}")
    ratio_rgit=$(median_of "${results[$workload,rgit]}")
    awk -v w="$workload" -v g="$ratio_git" -v r="$ratio_rgit" 'BEGIN {
      if (g <= 0) printf "%-14s n/a\n", w; else printf "%-14s %.2fx\n", w, r / g
    }'
  done
}

median_of() { # space-separated ns values
  # shellcheck disable=SC2086
  printf '%s\n' $1 | sort -n | awk '
    { a[NR] = $1 }
    END {
      if (NR == 0) exit 1
      if (NR % 2) print a[(NR + 1) / 2]; else print (a[NR / 2] + a[NR / 2 + 1]) / 2
    }'
}

status=0
for workload in many-files many-commits; do
  for tool in git rgit; do
    [[ -z ${failed[$workload,$tool]:-} ]] || status=1
  done
done

if [[ -n $out_dir ]]; then
  { print_environment; print_results; echo; echo "exit status: $status"; } | tee "$workdir/bench-report.txt"
else
  print_environment
  print_results
fi

exit "$status"
