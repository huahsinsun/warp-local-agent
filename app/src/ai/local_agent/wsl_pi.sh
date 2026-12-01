# The caller supplies only positional arguments and stdin, never shell source from the PTY.
mode=$1
distro=$2
user=$3
uid=$4
unit=$5
test_root=$6
shift 6

fail() {
    if [ "$mode" = update ]; then
        case "$1" in
            busy) printf '{"status":"busy"}\n' ;;
            missing|incompatible|source) printf '{"status":"unsupported"}\n' ;;
            *) printf '{"status":"unavailable"}\n' ;;
        esac
        exit 1
    fi
    printf 'warp-local-agent:%s\n' "$1"
    exit 1
}

[ "${WSL_DISTRO_NAME-}" = "$distro" ] &&
    [ "$(/usr/bin/id -u)" = "$uid" ] &&
    [ "$(/usr/bin/id -un)" = "$user" ] || fail identity

home=$(/usr/bin/getent passwd "$uid" | /usr/bin/cut -d : -f 6)
case "$home" in /*) ;; *) fail profile ;; esac
export HOME="$home"
root=${test_root:-"$home/.warp-local-agent"}

private_dir() {
    [ ! -L "$1" ] && [ -d "$1" ] && [ "$(/usr/bin/stat -c '%u:%a' -- "$1")" = "$uid:700" ]
}

if [ "$mode" = delete ]; then
    session=$1
    case "$session" in ''|*[!0-9a-f-]*) fail session ;; esac
    session_dir=$root/sessions/$session
    for dir in "$root" "$root/sessions" "$session_dir"; do
        [ ! -L "$dir" ] || fail session
        if [ ! -e "$dir" ]; then exit 0; fi
        private_dir "$dir" || fail session
    done
    umask 077
    [ ! -L "$session_dir/session.lock" ] || fail session
    exec 9<>"$session_dir/session.lock"
    /usr/bin/flock -n 9 || fail busy
    /usr/bin/rm -f -- "$session_dir/history.jsonl" "$session_dir/session.lock" &&
        /usr/bin/rmdir -- "$session_dir"
    exit $?
fi

if [ "$mode" = stop ]; then
    group=$(/usr/bin/systemctl --user show "$unit" --property=ControlGroup --value) || exit 1
    /usr/bin/systemctl --user stop "$unit" ||
        [ "$(/usr/bin/systemctl --user show "$unit" --property=LoadState --value)" = not-found ] || exit 1
    state=$(/usr/bin/systemctl --user show "$unit" --property=ActiveState --value) || exit 1
    case "$state" in inactive|failed) ;; *) exit 1 ;; esac
    events=/sys/fs/cgroup$group/cgroup.events
    if [ -n "$group" ] && [ -e "$events" ]; then
        /usr/bin/grep -qx 'populated 0' "$events" || exit 1
    fi
    if private_dir "$root" && private_dir "$root/profiles"; then
        /usr/bin/rm -rf -- "$root/profiles/$unit"
    fi
    exit 0
fi

if [ "$mode" = update ]; then
    search_path=$1
    source_lines=$2
    cd / || fail directory
else
    cwd=$1
    search_path=$2
    venv=$3
    shell=$4
    session=$5
    model=$6
    session_mode=$7
    ssh_auth_sock=${8-}
    cd -P -- "$cwd" && [ "$PWD" = "$cwd" ] || fail directory

    export PATH="$search_path" SHELL="$shell" PI_OFFLINE=1 NO_PROXY=127.0.0.1
    unset NODE_OPTIONS NODE_USE_ENV_PROXY HTTP_PROXY HTTPS_PROXY ALL_PROXY http_proxy https_proxy all_proxy
    if [ -n "$venv" ]; then
        export VIRTUAL_ENV="$venv"
    else
        unset VIRTUAL_ENV
    fi
    if [ -n "$ssh_auth_sock" ] && [ -S "$ssh_auth_sock" ]; then
        export SSH_AUTH_SOCK="$ssh_auth_sock"
    fi
fi

native_path() {
    [ -f "$1" ] && [ -x "$1" ] || return 1
    target=$(/usr/bin/readlink -f -- "$1") || return 1
    # WSL interop mounts are detected by their filesystem, including custom mount roots.
    case "$(/usr/bin/findmnt -n -o FSTYPE -T "$target")" in
        ext[234]|xfs|btrfs|tmpfs|overlay) printf '%s\n' "$target" ;;
        *) return 1 ;;
    esac
}

magic() {
    /usr/bin/od -An -v -tx1 -N4 -- "$1" | /usr/bin/tr -d ' \n'
}

linux_node() {
    node=$(native_path "$1") && [ "$(magic "$node")" = 7f454c46 ]
}

if [ "$mode" != update ]; then
    shell_target=$(native_path "$shell") && [ "$(magic "$shell_target")" = 7f454c46 ] || fail identity
fi

remaining=$search_path:
pi=
node=
managed_install=
managed_entry=
managed_runtime=
while [ -n "$remaining" ]; do
    prefix=${remaining%%:*}
    remaining=${remaining#*:}
    case "$prefix" in /*) ;; *) continue ;; esac
    candidate=$(native_path "$prefix/pi") || continue
    case "$(magic "$candidate")" in
        7f454c46) pi=$candidate ;;
        23212f*)
            case "$candidate" in
                */node_modules/@earendil-works/pi-coding-agent/*)
                    linux_node "$(PATH="$search_path" command -v node)" || fail incompatible
                    pi=$candidate
                    ;;
                */bin/pi)
                    install=${candidate%/bin/pi}/install
                    [ "$(/usr/bin/head -n 1 -- "$candidate")" = '#!/bin/sh' ] || continue
                    IFS= read -r release < "$install/current-version" || continue
                    case "$release" in ''|.|..|*[!a-zA-Z0-9._+-]*) continue ;; esac
                    entry=$(native_path "$install/releases/$release/node_modules/.bin/pi") || fail incompatible
                    case "$entry" in
                        */node_modules/@earendil-works/pi-coding-agent/*) ;;
                        *) fail incompatible ;;
                    esac
                    node_data=${XDG_DATA_HOME:-"$home/.local/share"}
                    if [ "$mode" = update ]; then node_data=$home/.local/share; fi
                    managed_node=$node_data/pi-node/current/bin/node
                    if [ ! -x "$managed_node" ]; then
                        managed_node=$(PATH="$search_path" command -v node)
                    fi
                    linux_node "$managed_node" || fail incompatible
                    managed_install=$(/usr/bin/readlink -f -- "$install") || fail incompatible
                    managed_entry=$entry
                    managed_runtime=$node
                    node=
                    pi=$candidate
                    ;;
            esac
            ;;
    esac
    [ -z "$pi" ] || break
done
[ -n "$pi" ] || fail missing

umask 077
if [ ! -e "$root" ]; then
    /usr/bin/mkdir -- "$root" || [ -d "$root" ] || fail profile
fi
private_dir "$root" || fail profile
case "$(/usr/bin/findmnt -n -o FSTYPE -T "$root")" in
    ext[234]|xfs|btrfs|tmpfs|overlay) ;;
    *) fail profile ;;
esac
if [ -n "$managed_install" ]; then
    locks=$root/pi-update-locks
    if [ ! -e "$locks" ]; then
        /usr/bin/mkdir -- "$locks" || [ -d "$locks" ] || fail profile
    fi
    private_dir "$locks" || fail profile
    key=$(printf '%s' "$managed_install" | /usr/bin/sha256sum)
    lock=$locks/${key%% *}
    [ ! -L "$lock" ] || fail profile
    exec 8>> "$lock"
    if [ "$mode" = update ]; then
        /usr/bin/flock -nx 8 || fail busy
    else
        /usr/bin/flock -ns 8 || fail updating
    fi
fi

if [ "$mode" = update ]; then
    [ -n "$managed_install" ] || fail source
    bindir=${managed_runtime%/*}
    npm=$(native_path "$bindir/npm") || fail source
    case "$npm" in
        "${bindir%/*}"/lib/node_modules/npm/bin/npm-cli.js|/usr/share/nodejs/npm/bin/npm-cli.js) ;;
        *) fail source ;;
    esac
    if [ ! -e "$root/profiles" ]; then
        /usr/bin/mkdir -- "$root/profiles" || [ -d "$root/profiles" ] || fail profile
    fi
    private_dir "$root/profiles" || fail profile
    profile=$root/profiles/$unit
    /usr/bin/mkdir -- "$profile" || fail profile
    trap '/usr/bin/rm -rf -- "$profile"' EXIT
    trap 'exit 1' HUP INT TERM
    /usr/bin/head -n "$source_lines" > "$profile/pi_maintenance.cjs" || fail profile
    cd -- "$profile" || fail profile
    /usr/bin/env -i PATH="$bindir:/usr/bin:/bin" "$managed_runtime" "$profile/pi_maintenance.cjs" \
        managed "$managed_install" "$managed_entry" "$npm" <&0
    exit $?
fi

session_dir=$root/sessions/$session
if [ "$session_mode" = resume ]; then
    private_dir "$session_dir" || fail session
fi
for dir in "$root/profiles" "$root/sessions" "$session_dir"; do
    if [ ! -e "$dir" ]; then
        /usr/bin/mkdir -- "$dir" || [ -d "$dir" ] || fail profile
    fi
    private_dir "$dir" || fail profile
done
session_file=$session_dir/history.jsonl
[ ! -L "$session_file" ] || fail session
if [ "$session_mode" = resume ]; then
    [ -f "$session_file" ] && [ -s "$session_file" ] || fail session
elif [ ! -e "$session_file" ]; then
    (set -C; : > "$session_file") || [ -f "$session_file" ] || fail session
fi
[ -f "$session_file" ] || fail session
exec 9<>"$session_dir/session.lock"
/usr/bin/flock -n 9 || fail busy

profile=$root/profiles/$unit
/usr/bin/mkdir -- "$profile" || fail profile
cleanup() {
    /usr/bin/rm -rf -- "$profile"
    /usr/bin/systemctl --user --no-block stop "$unit" >/dev/null 2>&1
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
export PI_CODING_AGENT_DIR="$profile"

if [ -n "$node" ]; then
    set -- "$node" "$pi"
else
    set -- "$pi"
fi
version=$(cd "$profile" && "$@" --version </dev/null) || fail incompatible
printf 'warp-local-agent:version %s\n' "$version"
IFS= read -r models && IFS= read -r settings || exit 1
printf '%s\n' "$models" > "$profile/models.json.tmp" &&
    /usr/bin/mv -T -- "$profile/models.json.tmp" "$profile/models.json" &&
    printf '%s\n' "$settings" > "$profile/settings.json" || fail profile

set -- "$@" --mode rpc --no-approve --no-extensions --no-mcp --no-skills --no-prompt-templates \
    --provider warp-local --model "$model" --tools read,bash,edit,write \
    --session-dir "$session_dir" --session "$session_file"
printf 'warp-local-agent:ready\n'
"$@" <&0
