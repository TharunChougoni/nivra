#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo "Usage: scripts/update-pi.sh [VERSION|latest] [--check-models JSON] [--pi-dir DIR] [--commit]"
}
version=
models=
pi_dir=$HOME/.pi/agent
commit=false
while (($#)); do
    case $1 in
        --check-models) models=${2:?missing models}; shift ;;
        --pi-dir) pi_dir=${2:?missing pi directory}; shift ;;
        --commit) commit=true ;;
        --help|-h) usage; exit ;;
        -*) usage >&2; exit 2 ;;
        *) [[ -z $version ]] || { usage >&2; exit 2; }; version=$1 ;;
    esac
    shift
done
if [[ $pi_dir != /* ]]; then pi_dir=$PWD/$pi_dir; fi
cd "$(dirname "$0")/../agent"
files=(package.json package-lock.json)
if "$commit" && ! git diff --quiet HEAD -- "${files[@]}"; then
    echo "agent_manifests_dirty" >&2
    exit 1
fi
if [[ ${version:-latest} == latest ]]; then
    version=$(npm view @earendil-works/pi-coding-agent version)
fi
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9a-zA-Z.-]+)?$ ]] || {
    echo "pi_exact_version_required" >&2
    exit 2
}

packages=(@earendil-works/pi-{agent-core,ai,coding-agent})
npm install --save-exact "${packages[@]/%/@$version}" || {
    echo "pi_install_failed: all three pi packages must be available at $version" >&2
    exit 1
}
node - "$version" "${packages[@]}" <<'JS'
const [, , version, ...packages] = process.argv;
const { dependencies } = require("./package.json");
const lock = require("./package-lock.json").packages;
for (const name of packages) {
  if (dependencies[name] !== version || lock["node_modules/" + name]?.version !== version ||
      require("./node_modules/" + name + "/package.json").version !== version) {
    console.error("pi_versions_diverged: expected " + name + " at " + version);
    process.exit(1);
  }
}
JS
npm run build
npm test
if [[ -n $models ]]; then
    [[ -d $pi_dir ]] || { echo "pi_directory_missing" >&2; exit 1; }
    node ../scripts/check-pi-models.mjs "$pi_dir" "" "$models"
fi
git diff HEAD -- "${files[@]}"
if "$commit" && ! git diff --quiet HEAD -- "${files[@]}"; then
    git commit --only -m "chore(agent): update pi to $version" -- "${files[@]}"
fi
