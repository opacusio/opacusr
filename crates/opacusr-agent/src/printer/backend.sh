#!/bin/sh
# ---------------------------------------------------------------------------
# OpacusR CUPS backend (installed by `opacusr-agent printer install`).
#
# CUPS runs this script for every job printed to the `OpacusR-Print` queue
# (device URI `opacusr:`). The job is verified to be a real PDF or PNG and
# copied into the OpacusR print-spool directory — the entry point of the
# protocol v12 print channel (opacusr-agent::print). The per-session host
# watcher scans that directory and offers every stable .pdf/.png document
# to the connected viewer, which prints it on ITS local printer after an
# explicit per-job prompt. Nothing ever prints on the host.
#
# Target directory resolution:
#   1. the directory encoded in the queue's device URI when it was created
#      as `lpadmin -v opacusr:/some/dir` (CUPS passes the full URI in
#      $DEVICE_URI) — used by OPACUSR_CONFIG_DIR setups that moved the
#      spool out of the default home location;
#   2. otherwise the printing user's own spool: <home>/OpacusR-Print
#      (home resolved from the passwd database by the job's user name).
#
# Exit codes follow the CUPS backend contract: 0 = the job was delivered
# into the spool, 2 = permanent failure (CUPS aborts the job, no retry).
#
# argv: job-id user title copies options [file]   (no args = discovery)
# ---------------------------------------------------------------------------

set -u

if [ $# -eq 0 ]; then
    # Discovery mode (lpinfo -v): device-class URI make-and-model info.
    printf 'direct opacusr: "OpacusR Virtual Printer" "Send a document to the OpacusR print spool"\n'
    exit 0
fi

job_id=$1
user=$2
title=$3
job_file=${6:-}

case $job_id in
    *[!0-9]*) job_id=0 ;;
esac

tmp=''
cleanup() {
    if [ -n "$tmp" ]; then rm -f "$tmp"; fi
}
trap cleanup EXIT INT TERM

# ---- read the job (CUPS passes a spool file when it can, else stdin) ------
tmp=$(mktemp "${TMPDIR:-/tmp}/opacusr-job.XXXXXX") || exit 2
if [ -n "$job_file" ] && [ -r "$job_file" ]; then
    cat "$job_file" > "$tmp" || exit 2
else
    cat > "$tmp" || exit 2
fi

# ---- verify the content is a real PDF or PNG (magic bytes) ----------------
# Hex of the first four bytes: 25504446 = "%PDF", 89504e47 = 0x89"PNG".
magic=$(od -An -tx1 -N4 "$tmp" 2>/dev/null | tr -d ' \n')
case $magic in
    25504446*) ext=pdf ;;
    89504e47*) ext=png ;;
    *)
        printf 'opacusr: job %s is not a PDF or PNG document — job rejected\n' "$job_id" >&2
        exit 2
        ;;
esac

# ---- resolve the target spool directory ------------------------------------
dir=''
case ${DEVICE_URI-} in
    opacusr:/*) dir=${DEVICE_URI#opacusr:} ;;
esac

if [ -z "$dir" ]; then
    if [ "$(uname)" = Darwin ]; then
        home=$(dscl . -read "/Users/$user" NFSHomeDirectory 2>/dev/null | awk '{print $2}')
        if [ -z "$home" ]; then
            if [ -d "/Users/$user" ]; then
                home="/Users/$user"
            else
                printf 'opacusr: cannot resolve the home directory of user «%s» — job rejected\n' "$user" >&2
                exit 2
            fi
        fi
    else
        home=$(getent passwd "$user" 2>/dev/null | cut -d: -f6)
        if [ -z "$home" ]; then
            home=$(awk -F: -v u="$user" '$1 == u {print $6; exit}' /etc/passwd 2>/dev/null)
        fi
    fi
    if [ -z "$home" ]; then
        printf 'opacusr: cannot resolve the home directory of user «%s» — job rejected\n' "$user" >&2
        exit 2
    fi
    dir="$home/OpacusR-Print"
fi

# ---- build a safe, unique file name ----------------------------------------
# The title comes from the printing application; only the characters safe
# for a file name survive, the rest becomes '_' (no path separators — the
# document always lands INSIDE the spool directory).
safe_title=$(printf '%s' "$title" | tr -c 'A-Za-z0-9._-' '_' | cut -c 1-64)
if [ -z "$safe_title" ]; then safe_title=document; fi
stamp=$(date +%s)
name="job${job_id}-${stamp}-${safe_title}.${ext}"

# ---- the spool directory must end up owned by the printing user ------------
# The watcher (running as that user) claims documents by rename; a
# root-owned directory it cannot write would break the channel silently.
# stat's owner query is platform-split (GNU -c / BSD -f).
dir_owner() {
    if [ "$(uname)" = Darwin ]; then
        stat -f %u "$1" 2>/dev/null
    else
        stat -c %u "$1" 2>/dev/null
    fi
}
if ! mkdir -p "$dir"; then
    printf 'opacusr: cannot create the spool directory %s\n' "$dir" >&2
    exit 2
fi
uid=$(id -u "$user" 2>/dev/null)
if [ -n "$uid" ] && [ "$(dir_owner "$dir")" != "$uid" ]; then
    chown "$user" "$dir" 2>/dev/null
    if [ "$(dir_owner "$dir")" != "$uid" ]; then
        printf 'opacusr: %s is not owned by «%s» and cannot be chowned — the agent watcher will not be able to claim documents\n' "$dir" "$user" >&2
        exit 2
    fi
fi

# ---- publish atomically (write to the temp name, then rename) --------------
target="$dir/$name"
mv -f "$tmp" "$target" || exit 2
tmp=''
chown "$user" "$target" 2>/dev/null
chmod 600 "$target" 2>/dev/null
printf 'opacusr: job %s accepted — %s\n' "$job_id" "$target"
exit 0
