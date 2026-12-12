#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo "Usage: scripts/deploy-agent.sh --host TARGET --identity KEY --agent-dir DIR --pi-dir DIR"
    echo "       [--config PAPER_JSON] [--models JSON] [--reason TAG] [--dry-run]"
}
host='' identity='' agent='' pi='' config='' models=''
reason="pi-update"
dry_run=false
while (($#)); do
    case $1 in
        --host) host=${2:?missing target}; shift ;;
        --identity) identity=${2:?missing key}; shift ;;
        --agent-dir) agent=${2:?missing agent directory}; shift ;;
        --pi-dir) pi=${2:?missing pi directory}; shift ;;
        --config) config=${2:?missing config}; shift ;;
        --models) models=${2:?missing models}; shift ;;
        --reason) reason=${2:?missing tag}; shift ;;
        --dry-run) dry_run=true ;;
        --help|-h) usage; exit ;;
        *) usage >&2; exit 2 ;;
    esac
    shift
done
if [[ -z $host || $host == -* || -z $identity || -z $agent || -z $pi ||
      ! $reason =~ ^[A-Za-z0-9._-]+$ ]]; then
    usage >&2
    exit 2
fi
if [[ $identity != /* ]]; then identity=$PWD/$identity; fi
cd "$(dirname "$0")/.."
dirty=$(git status --porcelain --untracked-files=all -- agent/)
[[ -z $dirty ]] || { echo "agent_checkout_dirty" >&2; exit 1; }

if "$dry_run"; then
    cat <<PLAN
Local: build and test committed agent, npm ci --omit=dev, tar production bundle
scp bundle and checker to $host (private staging directory)
Remote: tar -xzf bundle.tar.gz
node dist/src/main.js --agent-dir $pi --check (staged, config=${config:-none})
systemctl --user stop nivra-paper.service
cp -a $agent $agent.pre-$reason-<unique>
Back up $pi/models-store.json and replace the six agent package entries
PI_CODING_AGENT_DIR=$pi $agent/node_modules/.bin/pi update --models
node dist/src/main.js --agent-dir $pi --check (installed, including extra models)
systemctl --user start nivra-paper.service
systemctl --user is-active --quiet nivra-paper.service
Restore agent and catalog on failure, print rollback command on success
PLAN
    exit
fi

# Sent as Bash source over stdin. All arguments are quoted for the remote Bash.
deploy() {
    set -euo pipefail
    umask 077
    stage=$1
    agent=$(realpath -e -- "${2/#\~\//$HOME/}")
    pi=$(realpath -e -- "${3/#\~\//$HOME/}")
    config=${4/#\~\//$HOME/}
    if [[ -n $config ]]; then config=$(realpath -e -- "$config"); fi
    models=$5
    suffix=".pre-$6-${stage##*.}"
    backup=$agent$suffix
    catalog=$pi/models-store.json
    service=nivra-paper.service
    if [[ $agent == / || ! -f $agent/dist/src/main.js || ! -f $agent/package.json || ! -d $pi ||
          $pi/ == "$agent/"* || $agent/ == "$pi/"* || -e $backup || -e $catalog$suffix ]]; then
        echo "agent_install_invalid" >&2
        exit 1
    fi
    exec 9>>"$pi/.deploy-agent.lock"
    flock -n 9 || { echo "agent_deploy_busy" >&2; exit 1; }
    cd "$stage"
    tar -xzf bundle.tar.gz
    node check-pi-models.mjs "$pi" "$config" "$models" staged

    restart() {
        systemctl --user start "$service" && systemctl --user is-active --quiet "$service"
    }
    # Called by the remote EXIT trap.
    # shellcheck disable=SC2329
    recover() {
        trap - EXIT HUP INT TERM
        echo "agent_deploy_failed" >&2
        if "$swapping"; then
            bash "$rollback" || { echo "agent_rollback_failed" >&2; exit 1; }
        else
            restart || { echo "agent_restart_failed" >&2; exit 1; }
        fi
        exit 1
    }

    swapping=false
    rollback=$backup.rollback.sh
    trap 'recover' EXIT
    trap 'exit 1' HUP INT TERM
    systemctl --user stop "$service"
    cp -aT -- "$agent" "$backup"
    if [[ -f $catalog ]]; then cp -a -- "$catalog" "$catalog$suffix"; fi
    {
        echo 'set -euo pipefail'
        printf 'test -d %q\n' "$backup"
        printf 'systemctl --user stop %q\n' "$service"
        printf 'mv -T -- %q %q\n' "$agent" "$backup.failed"
        printf 'mv -T -- %q %q\n' "$backup" "$agent"
        if [[ -f $catalog ]]; then
            printf 'cp -aT -- %q %q\n' "$catalog$suffix" "$catalog"
        else
            printf 'rm -f -- %q\n' "$catalog"
        fi
        printf 'systemctl --user start %q\nsystemctl --user is-active --quiet %q\n' "$service" "$service"
    } > "$rollback"
    printf 'Rollback on host: bash %q\n' "$rollback"

    swapping=true
    for entry in node_modules dist prompts skills package.json package-lock.json; do
        rm -rf -- "${agent:?}/$entry"
        mv -- "$stage/$entry" "$agent/"
    done
    cd "$agent"
    PI_CODING_AGENT_DIR=$pi timeout 120 node_modules/.bin/pi update --models >/dev/null 2>&1 || {
        echo "pi_catalog_update_failed" >&2
        exit 1
    }
    node "$stage/check-pi-models.mjs" "$pi" "$config" "$models"
    restart
    trap - EXIT HUP INT TERM
    echo "agent_deployed"
}

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
git archive HEAD:agent | tar -x -C "$work"
(
    cd "$work"
    npm ci
    npm run build
    npm test
    mkdir bundle
    cp -a package.json package-lock.json dist prompts skills bundle/
    cd bundle
    npm ci --omit=dev
    tar -czf ../bundle.tar.gz .
)

options=(-o BatchMode=yes -o IdentitiesOnly=yes -i "$identity")
remote=(ssh "${options[@]}" "$host")
stage=$("${remote[@]}" 'mktemp -d /tmp/nivra-agent.XXXXXXXXXX')
[[ $stage =~ ^/tmp/nivra-agent\.[A-Za-z0-9]{10}$ ]] || exit 1
trap 'rm -rf -- "$work"; "${remote[@]}" "rm -rf -- $stage"' EXIT
scp "${options[@]}" "$work/bundle.tar.gz" scripts/check-pi-models.mjs "$host:$stage/"
{
    declare -f deploy
    printf 'deploy %q %q %q %q %q %q\n' "$stage" "$agent" "$pi" "$config" "$models" "$reason"
} | "${remote[@]}" 'bash -s'
