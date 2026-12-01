#!/usr/bin/env bash

# Source with a check name and an advisory target in minutes. The EXIT trap
# reports the elapsed command time and preserves the step's exit status.
ci_step_name=$1
ci_step_target=$2
ci_step_start=$SECONDS

ci_step_summary() {
  local elapsed=$((SECONDS - ci_step_start))
  local result='within target'
  local summary
  if (( elapsed > ci_step_target * 60 )); then
    result='over target'
  fi
  printf -v summary '%s took %dm%02ds (target %dm, %s).' \
    "$ci_step_name" "$((elapsed / 60))" "$((elapsed % 60))" "$ci_step_target" "$result"
  printf '%s\n' "$summary" || true
  if [[ -n ${GITHUB_STEP_SUMMARY:-} ]]; then
    printf '%s\n' "$summary" >> "$GITHUB_STEP_SUMMARY" || true
  fi
}

trap ci_step_summary EXIT
