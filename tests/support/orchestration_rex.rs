use rexkit::rex_client::RexClient;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub fn fixture(root: &Path) -> RexClient {
    let binary = root.join("fixture-rex");
    fs::write(
        &binary,
        r#"#!/bin/sh
set -eu
PATH=/usr/bin:/bin
cd "$(dirname "$0")"
printf '%s\n' "$*" >> calls
case "$1 $2" in
"whoami --json") printf '{"session_id":"session:test","block_id":"block:lead"}' ;;
"list --json") printf '{"sessions":[{"session_id":"session:test"}]}' ;;
"session inspect")
  printf '{"session_id":"session:test","windows":['
  sep=""
  for worker in worker-*; do
    [ -f "$worker" ] || continue
    n=${worker#worker-}
    printf '%s{"window_id":"window:%s","layers":[{"layer_id":"main","blocks":[{"block_id":"block:%s"}]}]}' "$sep" "$n" "$n"
    sep=,
  done
  printf ']}'
  ;;
"window new")
  [ ! -e reject-start ] || exit 7
  n=0
  if [ -f count ]; then n=$(cat count); fi
  n=$((n+1))
  printf '%s' "$n" > count
  while [ "$1" != "--" ]; do shift; done
  printf '%s' "$2" > "worker-$n"
  if [ -f missing-id ]; then printf '{}'; exit; fi
  printf '{"window_id":"window:%s","block_ids":["block:%s"]}' "$n" "$n"
  ;;
"block rename") printf '{}' ;;
"block call")
  n=${6#block:}
  case "$7" in
    process)
      case "$n" in
        lead) pid=40000 ;;
        next) pid=41000 ;;
        side) pid=42000 ;;
        *) pid=$((10000+n)); if [ -f changed-process ]; then pid=$((20000+n)); fi ;;
      esac
      printf '{"foreground":{"pid":%s,"name":"%s","cwd":"/simulated"}}' "$pid" "$(cat "worker-$n")"
      ;;
    program_resume_records)
      [ -e scope.json ] || exit 91
      printf '{"records":[{"chosen":true,"program":"claude","command":["claude","--resume","%s"]}]}' "$n" ;;
    program_status)
      [ -e scope.json ] || exit 91
      printf '{"records":[{"state":"idle"}]}' ;;
    title) printf '{"title":"worker"}' ;;

    format)
      if [ -f inject ] && [ "$n" = 1 ]; then
        if [ -f probed ]; then
          cat inject >> ".claude/projects/-simulated/1.jsonl"
          mv inject injected
        else
          : > probed
        fi
      fi
      if [ -f draft ]; then printf '{"text":"❯ draft text"}'
      elif [ -f queued ]; then printf '{"text":"Queued follow-up inputs"}'
      elif [ -f scope.json ]; then printf '{"text":"❯ "}'
      else printf '{"text":""}'; fi
      ;;
    *) exit 91 ;;
  esac
  ;;
"api call")
  [ "$5" = block.close ] || exit 92
  [ ! -f reject-close ] || exit 8
  n=$(printf '%s' "$6" | sed -n 's/.*"block_id":"block:\([0-9]*\)".*/\1/p')
  [ -n "$n" ] && [ -f "worker-$n" ] || exit 93
  if [ ! -f ignore-close ]; then mv "worker-$n" "closed-$n"; fi
  printf '{"ok":true}'
  ;;
*) exit 90 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    RexClient::with_binary(binary)
}
