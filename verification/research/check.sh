#!/usr/bin/env bash
set -euo pipefail
: "${TLA2TOOLS:?Set TLA2TOOLS to an absolute path to tla2tools.jar}"
proof=$(mktemp -d)
trap 'rm -rf "$proof"' EXIT
cp "$(dirname "$0")"/*.{cfg,tla} "$proof/"
cd "$proof"

check_model() {
  java -Xmx2g -XX:+UseParallelGC -cp "$TLA2TOOLS" tlc2.TLC -workers 2 -config "$1.cfg" "$2.tla"
}

for config in *.cfg; do
  model=${config%.cfg}
  echo "$model"
  check_model "$model" "$model" > result || { cat result; exit 1; }
  grep 'distinct states found' result | tail -1
done

reject_mutation() {
  local model=$1 switch=$2 expected=$3
  sed -e "s/$switch = TRUE/$switch = MUTATED/" -e "s/$switch = FALSE/$switch = TRUE/" \
      -e "s/$switch = MUTATED/$switch = FALSE/" "$model.cfg" > mutant.cfg
  if check_model mutant "$model" > result; then
    echo "Undetected mutation $switch" >&2
    exit 1
  fi
  grep -F "Invariant $expected is violated" result || { cat result; exit 1; }
}

reject_mutation ResearchScheduler CountNotes IdleRequiresEvidence
reject_mutation ResearchScheduler RepeatPlan OneBrief
reject_mutation ResearchScheduler LeakScore ExploreOnly
reject_mutation ResearchScheduler Fence StaleLeaseCannotCommit
reject_mutation ResearchLedger KeepTrials LifetimeTrialsMonotone
reject_mutation ResearchPromotion DualRelease NoEligibleWithoutValidatePass
reject_mutation ExitRace IgnoreSignal NoFalseExcuse
reject_mutation ResearchLedger RequireParent ScoredParent
reject_mutation ResearchLedger CountInvalid ClaimCount
reject_mutation ResearchLedger CodeGrant ValidateReadsOnlyByCode
reject_mutation ResearchLedger BoundLooks LooksWithinBudget
reject_mutation ResearchLedger LabelExposure ExposedNeverFreshValidate
reject_mutation ResearchLedger UniqueLook OneLookPerCandidatePerPartition
