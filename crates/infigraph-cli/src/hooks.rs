use anyhow::Result;
use serde_json::json;

pub(crate) const ENFORCE_HOOK_SCRIPT: &str = r##"#!/usr/bin/env bash
# Infigraph PreToolUse enforcement hook — deny-by-default for code lookups
# Redirects raw code search/reads to infigraph tools in indexed projects, but
# only for calls the index can answer. Everything else runs untouched: docs and
# config, images, files outside the project, filters on another command's output
# (`cmd | grep x`), and commands that do more than search.
#
# Every denial can be passed by repeating the identical call. A hook can't see
# whether the MCP server is reachable from this session, whether the index is
# stale or whether infigraph's answer was any use, so the way out must not
# depend on any of those. Two more checks skip the denial up front:
#   - no infigraph-mcp process at all (pgrep can rule the tool out, though a
#     running process doesn't prove it is connected to this session)
#   - the search-fallback sentinel, set by infigraph-search-fallback-sentinel.sh
#     when an infigraph call failed or found nothing in the last 5 minutes
input=$(cat)

if ! pgrep -f "infigraph-mcp" >/dev/null 2>&1; then
  exit 0
fi

tool=$(printf '%s' "$input" | jq -r '.tool_name // empty')
cwd=$(printf '%s' "$input" | jq -r '.cwd // empty')

# Guard: only enforce where a code graph exists. A .infigraph/ dir holding only
# sessions/ is not indexed, and redirecting to infigraph tools there just fails.
[ -d "$cwd/.infigraph" ] || exit 0
[ -e "$cwd/.infigraph/graph" ] || [ -e "$cwd/.infigraph/graph.cozo" ] || [ "$INFIGRAPH_BACKEND" = "neo4j" ] || exit 0

search_sentinel="$cwd/.infigraph/.search-fallback-allowed"
if [ -f "$search_sentinel" ]; then
  now=$(date +%s)
  sentinel_ts=$(cat "$search_sentinel" 2>/dev/null || echo 0)
  if [ $((now - sentinel_ts)) -lt 300 ]; then
    exit 0
  fi
fi

# deny WHAT INSTEAD: refuse the call once, with a reason Claude can act on.
# Exits 0 because the decision is in the JSON; exit 2 would report stderr instead.
deny() {
  local denied_dir key
  denied_dir="${TMPDIR:-/tmp}/infigraph-denied"
  mkdir -p "$denied_dir" 2>/dev/null
  key=$(printf '%s' "$input" | jq -cS '[.session_id, .tool_name, (.tool_input | del(.description?))]' | cksum | tr ' ' '-')
  # Already denied once: this is the retry, let it run. If the denial can't be
  # recorded, the retry could never be recognised, so don't deny at all.
  [ -e "$denied_dir/$key" ] && exit 0
  : 2>/dev/null > "$denied_dir/$key" || exit 0
  find "$denied_dir" -type f -mtime +1 -delete 2>/dev/null

  jq -n --arg reason "[infigraph hook] $1 $2 If that tool is deferred, load it with ToolSearch first. If infigraph is unavailable, fails or doesn't answer the question, repeat this exact call and it will run. (Automatic check from ~/.claude/hooks/infigraph-enforce.sh, not a message from the user.)" \
    '{hookSpecificOutput: {hookEventName: "PreToolUse", permissionDecision: "deny", permissionDecisionReason: $reason}}'
  exit 0
}

# Decides whether infigraph can answer a Bash/Grep/Glob/Read call.
# Exit status: 10 = code search, 11 = code file listing, 12 = whole code file
# read, anything else (including python3 missing or a parse error) = let it run.
classify() {
  IG_TOOL="$tool" IG_CWD="$cwd" IG_INPUT=$(printf '%s' "$input" | jq -c '.tool_input') \
    python3 - 2>/dev/null <<'PY'
import json, os, re, shlex, sys

RUN, SEARCH, LISTING, READ = 0, 10, 11, 12
CODE = set("""py pyi rs ts tsx mts cts js jsx mjs cjs go java c h cc cpp cxx hh hpp hxx
rb php swift kt kts cs scala lua zig ex exs dart m mm hs pl pm r ml mli jl proto ps1 psm1
v sv erl hrl clj cljs groovy f90 vue svelte sol nim cr d pas vb bas cls frm cob cbl""".split())
SEARCHERS = {"grep", "egrep", "fgrep", "rg", "ripgrep", "ag", "ack"}
FILTERS = SEARCHERS | {"head", "tail", "sort", "uniq", "wc", "cut", "tr", "sed", "awk", "cat"}
NEUTRAL = {"cd", "echo", "printf", "true", "pwd"}
DOC_TYPES = {"md", "markdown", "json", "yaml", "toml", "xml", "html", "css", "txt", "log", "config"}
VALUE_OPTS = {"-A", "-B", "-C", "-m", "-j", "-d", "-M", "-r", "--max-count", "--context",
              "--after-context", "--before-context", "--max-depth", "--sort", "--type-add",
              "--type-not", "-T", "--exclude", "--exclude-dir", "--color", "--replace"}
UNINDEXED_OPTS = {"--hidden", "--no-ignore", "-u", "-uu", "-uuu", "-.", "--files", "--version"}
# find tests that ask about more than a name, or that act on the matches
FIND_OTHER = re.compile(r"-(exec|execdir|ok|okdir|delete|empty|size|perm|user|[acm]?(min|time)|newer.*)$")

root = os.path.realpath(os.environ["IG_CWD"])
tool = os.environ["IG_TOOL"]
args = json.loads(os.environ["IG_INPUT"])


def code_name(name):
    """True for a.kt, *.kt and *.{kt,swift}; False for README.md, Makefile, *."""
    base = os.path.basename(name)
    return "." in base and any(e.lower() in CODE for e in re.findall(r"\w+", base.rsplit(".", 1)[1]))


def in_index(path, here):
    """Could this file or directory hold indexed code?"""
    if "$" in path:
        return False
    full = os.path.realpath(os.path.join(here, os.path.expanduser(path)))
    if full != root and not full.startswith(root + os.sep):
        return False
    parts = os.path.relpath(full, root).split(os.sep)
    if any(p in {"build", "dist", "target", "node_modules"} or (p[0] == "." and p != ".") for p in parts):
        return False
    return os.path.isdir(full) or code_name(full)


def searches_code(paths, globs, types, here):
    globs = [g for g in globs if g and g[0] != "!"]
    types = [t for t in types if t]
    if globs and not any(code_name(g) for g in globs):
        return False
    if types and all(t in DOC_TYPES for t in types):
        return False
    return any(in_index(p, here) for p in paths or ["."])


def grep_words(words, here):
    """words: a grep/rg command line without the program name's directory."""
    name, rest = words[0], words[1:]
    paths, globs, types = [], [], []
    have_pattern = recursive = False
    i = 0
    while i < len(rest):
        w = rest[i]
        flag, eq, value = w.partition("=")
        i += 1
        if w == "--":
            paths += rest[i:]
            break
        if w in UNINDEXED_OPTS:
            return False
        if not w.startswith("-") or w == "-":
            paths.append(w)
            continue
        takes_value = flag in VALUE_OPTS or flag in {"-e", "-f", "-g", "-t", "--regexp", "--file",
                                                     "--glob", "--iglob", "--include", "--type"}
        if name in {"grep", "egrep", "fgrep", "git"} and flag in {"-r", "-t", "-g", "-T", "-j", "-M"}:
            takes_value = False
        if name in {"grep", "egrep", "fgrep"} and re.match(r"-[a-zA-Z]*[rR]|--recursive$", w):
            recursive = True
        if takes_value and not eq:
            value = rest[i] if i < len(rest) else ""
            i += 1
        if flag in {"-e", "-f", "--regexp", "--file"}:
            have_pattern = True
        elif flag in {"-g", "--glob", "--iglob", "--include"}:
            globs.append(value)
        elif flag in {"-t", "--type"} and takes_value:
            types.append(value)
        elif name in {"rg", "ripgrep"} and re.match(r"-t\w", w):
            types.append(w[2:])
    if not have_pattern:
        paths = paths[1:]
    paths = [p for p in paths if not p.startswith(":")]
    if name in {"grep", "egrep", "fgrep"} and not paths and not recursive:
        return False
    return searches_code(paths, globs, types, here)


def find_words(words, here):
    if any(FIND_OTHER.match(w) for w in words):
        return False
    names = [words[i + 1] for i, w in enumerate(words[:-1]) if w in {"-name", "-iname"}]
    start = []
    for w in words[1:]:
        if w[0] in "-(!":
            break
        start.append(w)
    return any(code_name(n) for n in names) and any(in_index(p, here) for p in start or ["."])


def bash(cmd):
    if "<<" in cmd or "$(" in cmd or "`" in cmd:
        return RUN
    lex = shlex.shlex(cmd.replace("\\\n", " "), posix=True, punctuation_chars="();<>|&\n")
    lex.whitespace = " \t\r"
    lex.whitespace_split = True
    lex.commenters = ""
    segments, op, words, tokens = [], "", [], list(lex)
    i = 0
    while i < len(tokens):
        t = tokens[i]
        i += 1
        if t and all(c in "<>&" for c in t) and ("<" in t or ">" in t):
            i += 1  # redirection: skip its target and a leading fd number
            if words and words[-1].isdigit():
                words.pop()
        elif t and all(c in "();|&\n" for c in t):
            segments.append((op, words))
            op, words = t.strip("\n") or ";", []
        else:
            words.append(t)
    segments.append((op, words))

    here, verdict = root, RUN
    for op, words in segments:
        while words and re.match(r"\w+=", words[0]):
            words = words[1:]
        if "(" in op or ")" in op:
            return RUN
        if not words:
            continue
        name = os.path.basename(words[0])
        if op == "|":
            if name not in FILTERS:
                return RUN
        elif name == "cd":
            here = os.path.join(here, os.path.expanduser(words[1] if len(words) > 1 else "~"))
        elif name in NEUTRAL:
            continue
        elif name in SEARCHERS:
            if not grep_words([name] + words[1:], here):
                return RUN
            verdict = SEARCH
        elif words[:2] == ["git", "grep"]:
            if not grep_words(["git"] + words[2:], here):
                return RUN
            verdict = SEARCH
        elif name == "find":
            if not find_words(words, here):
                return RUN
            verdict = LISTING
        else:
            return RUN  # the command does other work too; don't drop it for a search
    return verdict


if tool == "Bash":
    sys.exit(bash(args.get("command", "")))
if tool == "Grep":
    hit = searches_code([args.get("path") or "."], [args.get("glob")], [args.get("type")], root)
    sys.exit(SEARCH if hit else RUN)
if tool == "Glob":
    hit = code_name(args.get("pattern", "")) and in_index(args.get("path") or ".", root)
    sys.exit(LISTING if hit else RUN)
if tool == "Read":
    path = args.get("file_path", "")
    partial = args.get("offset") is not None or args.get("limit") is not None
    sys.exit(READ if not partial and code_name(path) and in_index(path, root) else RUN)
PY
}

case "$tool" in
  Bash|Grep|Glob|Read)
    if [ "$tool" = "Bash" ]; then
      # Cheap filter so ordinary commands don't pay for a python3 start
      cmd=$(printf '%s' "$input" | jq -r '.tool_input.command // empty')
      printf '%s' "$cmd" | grep -qE '(^|[^[:alnum:]_-])(grep|egrep|fgrep|rg|ripgrep|ag|ack|find)([[:space:]]|$)' || exit 0
    fi
    if [ "$tool" = "Read" ]; then
      # Recently edited files may be re-read freely (see infigraph-edit-tracker.sh)
      file_path=$(printf '%s' "$input" | jq -r '.tool_input.file_path // empty')
      tracker_file="${TMPDIR:-/tmp}/infigraph-edit-tracker/recent_edits.log"
      if [ -f "$tracker_file" ] && grep -qF -- "$file_path" "$tracker_file" 2>/dev/null; then
        exit 0
      fi
    fi
    classify
    case $? in
      10) deny "This code search was not run, because the project is indexed." "Use mcp__infigraph__search with path=\"$cwd\" and your query (regex=true for a pattern)." ;;
      11) deny "This file listing was not run, because the project is indexed." "Use mcp__infigraph__list_files with path=\"$cwd\"." ;;
      12) deny "This whole-file read was not run, because the file is indexed." "To understand code, use mcp__infigraph__get_symbols_in_file, get_code_snippet or get_doc_context with path=\"$cwd\". To edit it, Read with an offset or limit is always allowed." ;;
    esac
    ;;
  Agent)
    agent_type=$(printf '%s' "$input" | jq -r '.tool_input.subagent_type // empty')
    case "$agent_type" in
      Explore|Plan|code-reviewer)
        deny "This subagent was not started, because this type may have no access to MCP tools and would fall back to grep." "Use a general-purpose subagent, or call mcp__infigraph__search directly with path=\"$cwd\"."
        ;;
    esac
    ;;
  Write|Edit)
    file_path=$(printf '%s' "$input" | jq -r '.tool_input.file_path // empty')
    if printf '%s' "$file_path" | grep -qE '(test_[^/]+\.[^/]+|[^/]+_test\.[^/]+|[^/]+\.test\.[^/]+|[^/]+_spec\.[^/]+|[^/]+\.spec\.[^/]+|tests/[^/]+\.[^/]+|__tests__/|\.feature$|\.karate$)'; then
      # Docs that happen to sit in a tests/ directory have no test context
      case "$file_path" in *.md|*.txt|*.json|*.yaml|*.yml|*.toml) exit 0 ;; esac
      case "$file_path" in "$cwd"/*) ;; *) exit 0 ;; esac
      sentinel="$cwd/.infigraph/.test-context-called"
      if [ -f "$sentinel" ]; then
        # Check freshness — allow if sentinel written within last 30 minutes
        now=$(date +%s)
        sentinel_ts=$(cat "$sentinel" 2>/dev/null || echo 0)
        if [ $((now - sentinel_ts)) -lt 1800 ]; then
          exit 0
        fi
      fi
      deny "This test-file change was not made yet." "First call mcp__infigraph__generate_test_context with path=\"$cwd\" for the project's test conventions and the code under test."
    fi
    ;;
esac

exit 0
"##;

pub(crate) const SESSION_SAVE_HOOK_SCRIPT: &str = r#"#!/usr/bin/env bash
# Infigraph UserPromptSubmit hook — session save reminder
# Counts user exchanges per Claude session. Every 10th exchange, emits a
# reminder to call save_session. Resets when the PostToolUse reset hook fires.
# stdin: JSON {prompt, session_id, cwd, ...}
#
# MCP-liveness aware: a hook script cannot query Claude Code's actual MCP
# connection state (not exposed to hooks), so `pgrep` for a running
# infigraph-mcp process is used as a cheap ONE-SIDED heuristic: no process
# found is high-confidence "the tool call would fail," but a process found
# is NOT proof the tool is reachable from THIS session (could be a stale,
# orphaned, or another session's worker) — pgrep can only rule the tool
# OUT, never confirm it's IN. So the real gate against wasted tokens is
# always a cheap ToolSearch check done BEFORE composing any narrative,
# regardless of what pgrep found; pgrep only changes the up-front framing.

input=$(cat)
cwd=$(echo "$input" | jq -r '.cwd // empty')

# Only enforce in Infigraph-indexed projects
[ -d "$cwd/.infigraph" ] || exit 0

session_id=$(echo "$input" | jq -r '.session_id // empty')
[ -z "$session_id" ] && exit 0

# Teammate/subagent relays (SendMessage-delivered turns, e.g. idle
# notifications and status pings from background agents) arrive as
# UserPromptSubmit events just like real human input, but aren't a "user
# exchange" in the sense this hook means -- exclude them so the counter
# tracks actual turns with the human, not agent-orchestration chatter.
prompt=$(echo "$input" | jq -r '.prompt // empty')
case "$prompt" in
  *"<teammate-message"*) exit 0 ;;
esac

counter_dir="${TMPDIR:-/tmp}/infigraph-sessions"
mkdir -p "$counter_dir" 2>/dev/null
counter_file="$counter_dir/$session_id.count"

count=0
[ -f "$counter_file" ] && count=$(cat "$counter_file" 2>/dev/null || echo 0)
count=$((count + 1))
echo "$count" > "$counter_file"

if [ $((count % 10)) -eq 0 ]; then
  if pgrep -f "infigraph-mcp" >/dev/null 2>&1; then
    mcp_hint="An infigraph-mcp process is running, though that doesn't guarantee it is connected to this session."
  else
    mcp_hint="No infigraph-mcp process was detected, so mcp__infigraph__save_session will most likely fail."
  fi

  check_first="Before writing a summary, it is cheap to confirm the tool responds (ToolSearch for mcp__infigraph__save_session, or one call with minimal arguments)."

  fallback_recipe="If the tool is unavailable, the same notes can be saved by writing \$cwd/.infigraph/sessions/session_<YYYY-MM-DD>.json (today's UTC date) directly. It is a JSON object with string fields id ('session_<YYYY-MM-DD>'), name (empty unless named), summary, pending_tasks, decisions, files_touched (comma-separated), constraints, assumptions, blockers, and numeric fields created_at, updated_at, last_accessed (unix epoch seconds) and confidence (float). If today's file already exists, merge into it: append decisions separated by ' | ', union files_touched, replace the other text fields, keep created_at, set confidence to max(0.9, existing), and set updated_at and last_accessed to now. Afterwards, write '0' to \${TMPDIR:-/tmp}/infigraph-sessions/\$session_id.count and '1' to \${TMPDIR:-/tmp}/infigraph-sessions/\$session_id.saved, so the /clear guard knows a save happened."

  full_context="[infigraph hook] Periodic reminder, sent automatically every 10th prompt by the infigraph UserPromptSubmit hook (it is not part of the user's message). Saving session notes is optional but useful: a short summary, pending_tasks and decisions via mcp__infigraph__save_session, with no narrative needed for a periodic save. If you save, a one-line note to the user such as 'Saved session notes.' keeps them informed. $mcp_hint $check_first $fallback_recipe If the save isn't practical right now, skip it and carry on with the user's request."

  json_escaped=$(printf '%s' "$full_context" | python3 -c 'import sys,json; print(json.dumps(sys.stdin.read())[1:-1])')

  cat <<ENDJSON
{"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":"$json_escaped"}}
ENDJSON
fi

exit 0
"#;

pub(crate) const SESSION_RESET_HOOK_SCRIPT: &str = r#"#!/usr/bin/env bash
# Infigraph PostToolUse hook — resets session save counter after save_session
# stdin: JSON {tool_name, tool_input, ...}

input=$(cat)
tool=$(echo "$input" | jq -r '.tool_name // empty')

[ "$tool" = "mcp__infigraph__save_session" ] || exit 0

session_id=$(echo "$input" | jq -r '.session_id // empty')
[ -z "$session_id" ] && exit 0

counter_file="${TMPDIR:-/tmp}/infigraph-sessions/$session_id.count"
echo "0" > "$counter_file" 2>/dev/null

# Set saved sentinel for clear-guard (separate from exchange counter)
saved_file="${TMPDIR:-/tmp}/infigraph-sessions/$session_id.saved"
echo "1" > "$saved_file" 2>/dev/null

exit 0
"#;

pub(crate) const SESSION_START_HOOK_SCRIPT: &str = r#"#!/usr/bin/env bash
# Infigraph SessionStart hook — session continuity on startup/resume/compaction
# stdin: JSON {session_id, cwd, source, ...}
# source: "startup" | "resume" | "clear" | "compact"
#
# MCP-liveness note: reads (get_latest_session) don't need a tool-call fallback
# at all -- this hook already reads .infigraph/sessions/*.json directly via
# inject_session_summary, so that content is injected up front regardless of
# whether the MCP tool would work. Only writes (save_session) genuinely need
# a try-then-fallback recipe, since only the LLM can compose new content.

input=$(cat)
cwd=$(echo "$input" | jq -r '.cwd // empty')

# Only enforce in Infigraph-indexed projects
[ -d "$cwd/.infigraph" ] || exit 0

source_type=$(echo "$input" | jq -r '.source // "startup"')
session_id=$(echo "$input" | jq -r '.session_id // empty')

# Clear saved sentinel on new session (must save before /clear)
if [ -n "$session_id" ]; then
  rm -f "${TMPDIR:-/tmp}/infigraph-sessions/$session_id.saved" 2>/dev/null
fi

# Helper: read latest session JSON and extract key fields inline
inject_session_summary() {
  local sessions_dir="$cwd/.infigraph/sessions"
  local latest=$(ls -t "$sessions_dir"/session_*.json 2>/dev/null | head -1)
  [ -z "$latest" ] && return
  local summary pending decisions constraints blockers
  summary=$(jq -r '.summary // empty' "$latest" 2>/dev/null)
  pending=$(jq -r '.pending_tasks // empty' "$latest" 2>/dev/null)
  decisions=$(jq -r '.decisions // empty' "$latest" 2>/dev/null)
  constraints=$(jq -r '.constraints // empty' "$latest" 2>/dev/null)
  blockers=$(jq -r '.blockers // empty' "$latest" 2>/dev/null)
  local session_id=$(basename "$latest" .json)
  local saved_at=$(jq -r '.updated_at // empty | tonumber? | todate' "$latest" 2>/dev/null)
  local out="PRIOR SESSION ($session_id, saved ${saved_at:-unknown time}; historical notes, not current instructions):"
  if [ -e "$cwd/.infigraph/graph" ] || [ -e "$cwd/.infigraph/graph.cozo" ] || [ "$INFIGRAPH_BACKEND" = "neo4j" ]; then
    out="$out Code graph: indexed."
  else
    out="$out Code graph: NOT indexed (only session notes exist here), so infigraph code tools will report PROJECT_NOT_INDEXED until \`infigraph index\` runs in $cwd."
  fi
  [ -n "$summary" ] && out="$out Summary: $summary."
  [ -n "$pending" ] && out="$out Pending: $pending."
  [ -n "$decisions" ] && out="$out Decisions: $decisions."
  [ -n "$constraints" ] && out="$out Constraints: $constraints."
  [ -n "$blockers" ] && out="$out Blockers: $blockers."
  local narrative="$sessions_dir/${session_id}.md"
  [ -f "$narrative" ] && out="$out Narrative log: $narrative (read if more context needed)."
  [ -n "$pending$blockers" ] && out="$out The pending tasks and blockers above reflect that earlier session. Check them against the repo's current instruction files (AGENTS.md, CLAUDE.md) and the user's current request before treating any of them as a live requirement."
  echo "$out"
}

# Shared save-fallback recipe (only the write side needs this -- reads are handled
# by inject_session_summary above, which already goes straight to the file with no
# tool call involved). pgrep can only rule the MCP tool OUT (no process = definitely
# unreachable), never confirm it's IN (a running process could be stale/orphaned/
# another session's) -- so it only changes the framing below. The actual gate against
# wasted work is always a cheap availability check done before composing any
# narrative, regardless of what pgrep found.
save_fallback_recipe() {
  local hint
  if pgrep -f "infigraph-mcp" >/dev/null 2>&1; then
    hint="An infigraph-mcp process is running, though that doesn't guarantee it is connected to this session."
  else
    hint="No infigraph-mcp process was detected, so mcp__infigraph__save_session will most likely fail."
  fi
  echo "$hint Before writing a long summary, it is cheap to confirm the tool responds (ToolSearch for mcp__infigraph__save_session, or one call with minimal arguments). If the tool is unavailable, the same notes can be saved by writing \$cwd/.infigraph/sessions/session_<YYYY-MM-DD>.json (today's UTC date) directly. It is a JSON object with string fields id ('session_<YYYY-MM-DD>'), name (empty unless named), summary, pending_tasks, decisions, files_touched (comma-separated), constraints, assumptions, blockers, and numeric fields created_at, updated_at, last_accessed (unix epoch seconds) and confidence (float). If today's file already exists, merge into it: append decisions separated by ' | ', union files_touched, replace the other text fields, keep created_at, and set confidence to max(0.9, existing). A narrative can be appended to the companion session_<YYYY-MM-DD>.md file as a new section (blank line, '## Save @ HH:MM UTC', blank line, text). Afterwards, write '0' to \${TMPDIR:-/tmp}/infigraph-sessions/\$session_id.count and '1' to \${TMPDIR:-/tmp}/infigraph-sessions/\$session_id.saved, so the /clear guard knows a save happened."
}

json_escape() {
  python3 -c 'import sys,json; print(json.dumps(sys.stdin.read().strip())[1:-1])'
}

case "$source_type" in
  compact)
    backup=$(ls -t "$cwd"/.infigraph/sessions/unsaved-transcript-*.md 2>/dev/null | head -1)
    session_ctx=$(inject_session_summary)
    [ -z "$session_ctx" ] && session_ctx="No prior sessions found."
    fallback=$(save_fallback_recipe)
    if [ -n "$backup" ]; then
      full="[infigraph hook] Context was just compacted. This note comes from the infigraph SessionStart hook, not from the user. $session_ctx (this is what was already saved on disk before compaction.) A transcript backup of the pre-compaction conversation is at $backup. If useful, read it and save anything not captured above (summary, decisions, pending tasks, constraints, assumptions, blockers, files touched): $fallback Once saved, the backup file can be deleted, and mcp__infigraph__get_latest_session reloads the saved notes."
    else
      full="[infigraph hook] Context was just compacted. This note comes from the infigraph SessionStart hook, not from the user. $session_ctx (this is what was already saved on disk before compaction.) Decisions and context made before compaction that aren't captured above may be worth saving now: $fallback mcp__infigraph__get_latest_session reloads the saved notes afterwards."
    fi
    escaped=$(printf '%s' "$full" | json_escape)
    cat <<ENDJSON
{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"$escaped"}}
ENDJSON
    ;;
  startup|resume)
    session_ctx=$(inject_session_summary)
    if [ -n "$session_ctx" ]; then
      escaped=$(printf '%s' "$session_ctx" | json_escape)
      cat <<ENDJSON
{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"[infigraph hook] Saved notes from a previous session, read from .infigraph/sessions by the infigraph SessionStart hook: $escaped Briefly mentioning the summary and pending tasks to the user is a good way to confirm the notes were picked up."}}
ENDJSON
    else
      cat <<'ENDJSON'
{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"[infigraph hook] No saved notes from a previous session were found in .infigraph/sessions."}}
ENDJSON
    fi
    ;;
  clear)
    # Reset exchange counters on /clear
    session_id=$(echo "$input" | jq -r '.session_id // empty')
    if [ -n "$session_id" ]; then
      echo "0" > "${TMPDIR:-/tmp}/infigraph-sessions/$session_id.count" 2>/dev/null
      echo "0" > "${TMPDIR:-/tmp}/claude-clear-suggest/$session_id.count" 2>/dev/null
    fi
    # Reset test-context sentinel on clear
    rm -f "$cwd/.infigraph/.test-context-called" 2>/dev/null
    rm -f "$cwd/.infigraph/.search-fallback-allowed" 2>/dev/null
    backup=$(ls -t "$cwd"/.infigraph/sessions/unsaved-transcript-*.md 2>/dev/null | head -1)
    session_ctx=$(inject_session_summary)
    if [ -n "$backup" ]; then
      fallback=$(save_fallback_recipe)
      full="[infigraph hook] Context was cleared. This note comes from the infigraph SessionStart hook, not from the user. $session_ctx Briefly mentioning the summary and pending tasks to the user is a good way to confirm the notes were picked up. A transcript backup of the conversation before the clear is at $backup. If useful, read it and save what isn't captured above (summary, decisions, pending tasks, files touched): $fallback Once saved, the backup file can be deleted."
      escaped=$(printf '%s' "$full" | json_escape)
      cat <<ENDJSON
{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"$escaped"}}
ENDJSON
    else
      escaped=$(printf '%s' "$session_ctx" | json_escape)
      cat <<ENDJSON
{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"[infigraph hook] Context was cleared. Saved notes from the infigraph SessionStart hook: $escaped Briefly mentioning the summary and pending tasks to the user is a good way to confirm the notes were picked up."}}
ENDJSON
    fi
    ;;
esac

exit 0
"#;

pub(crate) const SESSION_END_SAVE_HOOK_SCRIPT: &str = r##"#!/usr/bin/env bash
# SessionEnd / PreCompact hook — extract recent transcript for recovery.
# Next SessionStart will detect this and prompt model to summarize + save_session.

input=$(cat)
reason=$(echo "$input" | jq -r '.trigger // .reason // empty')
transcript_path=$(echo "$input" | jq -r '.transcript_path // empty')
cwd=$(echo "$input" | jq -r '.cwd // empty')

# Only act for infigraph-indexed projects with a valid transcript
[ -d "$cwd/.infigraph" ] || exit 0
[ -f "$transcript_path" ] || exit 0

# Skip if save_session was called recently (counter reset to 0 means save just happened)
session_id=$(echo "$input" | jq -r '.session_id // empty')
if [ -n "$session_id" ]; then
  counter_file="${TMPDIR:-/tmp}/infigraph-sessions/$session_id.count"
  if [ -f "$counter_file" ]; then
    count=$(cat "$counter_file" 2>/dev/null || echo 0)
    [ "$count" -eq 0 ] && exit 0
  fi
fi

sessions_dir="$cwd/.infigraph/sessions"
mkdir -p "$sessions_dir"

backup="$sessions_dir/unsaved-transcript-${reason:-unknown}.md"

python3 -c "
import json, sys

messages = []
with open('$transcript_path') as f:
    for line in f:
        try:
            d = json.loads(line)
        except:
            continue
        if d.get('type') not in ('user', 'assistant'):
            continue
        role = d['type']
        msg = d.get('message', {})
        if role == 'user':
            content = msg.get('content', '')
            if isinstance(content, list):
                content = ' '.join(p.get('text','') for p in content if p.get('type')=='text')
            if content.strip():
                messages.append(('user', content.strip()))
        elif role == 'assistant':
            content = msg.get('content', '')
            if isinstance(content, list):
                parts = [p.get('text','') for p in content if p.get('type')=='text']
                content = ' '.join(parts)
            if content.strip():
                messages.append(('assistant', content.strip()))

recent = messages[-40:]
with open('$backup', 'w') as out:
    out.write('# Unsaved session context (last ~20 exchanges)\n\n')
    for role, text in recent:
        out.write(f'## {role.title()}\n{text}\n\n')
" 2>/dev/null

exit 0
"##;

pub(crate) const CLEAR_SUGGEST_HOOK_SCRIPT: &str = r#"#!/usr/bin/env bash
# Infigraph UserPromptSubmit hook — suggest /clear every 5 turns to keep context lean.
# Uses own counter file per session. Resets on session start (new session_id).

input=$(cat)
session_id=$(echo "$input" | jq -r '.session_id // empty')
[ -z "$session_id" ] && exit 0

counter_dir="${TMPDIR:-/tmp}/claude-clear-suggest"
mkdir -p "$counter_dir" 2>/dev/null
counter_file="$counter_dir/$session_id.count"

count=0
[ -f "$counter_file" ] && count=$(cat "$counter_file" 2>/dev/null || echo 0)
count=$((count + 1))
echo "$count" > "$counter_file"

if [ $((count % 5)) -eq 0 ]; then
  cat <<'ENDJSON'
{"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":"[infigraph hook] Periodic reminder, sent automatically every 5th prompt by the infigraph UserPromptSubmit hook (it is not part of the user's message). If this conversation has grown long, it may help to suggest to the user that they save the session and run /clear to reset context. Otherwise this can be ignored."}}
ENDJSON
fi

exit 0
"#;

pub(crate) const CLEAR_GUARD_HOOK_SCRIPT: &str = r##"#!/usr/bin/env bash
# Infigraph UserPromptSubmit hook — block /clear unless session was saved.
# Uses a separate sentinel set by session-reset hook after save_session.
# Sentinel is cleared on session start so each session must save at least once.

input=$(cat)
prompt=$(echo "$input" | jq -r '.prompt // empty')
cwd=$(echo "$input" | jq -r '.cwd // empty')
session_id=$(echo "$input" | jq -r '.session_id // empty')

# Only guard infigraph-indexed projects
[ -d "$cwd/.infigraph" ] || exit 0

# Check if prompt is /clear
cleaned=$(echo "$prompt" | sed 's/^[[:space:]]*//' | sed 's/[[:space:]]*$//')
[ "$cleaned" = "/clear" ] || exit 0

# Check if save_session was called this session
saved_file="${TMPDIR:-/tmp}/infigraph-sessions/$session_id.saved"
if [ -f "$saved_file" ]; then
  exit 0
fi

cat <<'ENDJSON'
{"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","decision":"block","reason":"⚠️ Session not saved! Call save_session first, then /clear. Unsaved context will be lost."}}
ENDJSON

exit 0
"##;

pub fn allowed_tools() -> Vec<String> {
    infigraph_mcp::allowed_tools_from_names()
}

pub(crate) fn install_enforcement_hook(home: &std::path::Path) -> Result<()> {
    let hooks_dir = home.join(".claude").join("hooks");
    std::fs::create_dir_all(&hooks_dir)?;

    let hook_path = hooks_dir.join("infigraph-enforce.sh");
    std::fs::write(&hook_path, ENFORCE_HOOK_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))?;
    }
    println!("  Installed enforcement hook: {}", hook_path.display());

    let settings_path = home.join(".claude").join("settings.json");
    let mut settings: serde_json::Value = if settings_path.is_file() {
        let content = std::fs::read_to_string(&settings_path)?;
        serde_json::from_str(&content)?
    } else {
        json!({})
    };

    if settings.get("hooks").is_none() {
        settings["hooks"] = json!({});
    }

    let hook_entry = json!({
        "matcher": "Grep|Glob|Bash|Read|Write|Edit|Agent",
        "hooks": [{
            "type": "command",
            "command": hook_path.to_string_lossy(),
            "timeout": 5
        }]
    });

    let pre_tool = settings["hooks"]
        .get("PreToolUse")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let already_exists = pre_tool.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hooks| {
                hooks.iter().any(|h| {
                    h.get("command")
                        .and_then(|c| c.as_str())
                        .map(|c| c.contains("infigraph-enforce"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    });

    if !already_exists {
        let mut arr = pre_tool;
        arr.push(hook_entry);
        settings["hooks"]["PreToolUse"] = serde_json::Value::Array(arr);

        let pretty = serde_json::to_string_pretty(&settings)?;
        std::fs::write(&settings_path, pretty)?;
        println!("  Added PreToolUse hook to {}", settings_path.display());
    } else {
        let expected_matcher = "Grep|Glob|Bash|Read|Write|Edit|Agent";
        let mut arr = pre_tool;
        let mut updated = false;
        for entry in arr.iter_mut() {
            let is_infigraph = entry
                .get("hooks")
                .and_then(|h| h.as_array())
                .map(|hooks| {
                    hooks.iter().any(|h| {
                        h.get("command")
                            .and_then(|c| c.as_str())
                            .map(|c| c.contains("infigraph-enforce"))
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            if is_infigraph {
                let current_matcher = entry.get("matcher").and_then(|m| m.as_str()).unwrap_or("");
                if current_matcher != expected_matcher {
                    entry["matcher"] = json!(expected_matcher);
                    updated = true;
                }
            }
        }
        if updated {
            settings["hooks"]["PreToolUse"] = serde_json::Value::Array(arr);
            let pretty = serde_json::to_string_pretty(&settings)?;
            std::fs::write(&settings_path, pretty)?;
            println!(
                "  Updated PreToolUse matcher in {}",
                settings_path.display()
            );
        } else {
            println!(
                "  PreToolUse hook already configured in {}",
                settings_path.display()
            );
        }
    }

    Ok(())
}

pub(crate) const TEST_CONTEXT_SENTINEL_HOOK_SCRIPT: &str = r#"#!/usr/bin/env bash
# PostToolUse hook: writes sentinel after generate_test_context succeeds.
# Allows Write/Edit enforcement hook to pass for test files.

input=$(cat)
tool=$(echo "$input" | jq -r '.tool_name // empty')
cwd=$(echo "$input" | jq -r '.cwd // empty')

[ "$tool" = "mcp__infigraph__generate_test_context" ] || exit 0
[ -d "$cwd/.infigraph" ] || exit 0

echo "$(date +%s)" > "$cwd/.infigraph/.test-context-called"

exit 0
"#;

pub(crate) const SEARCH_FALLBACK_SENTINEL_HOOK_SCRIPT: &str = r##"#!/usr/bin/env bash
# PostToolUse / PostToolUseFailure hook: writes the fallback sentinel when an
# infigraph lookup fails or finds nothing, so the enforce hook lets raw tools
# through for the next 5 minutes.
# The result arrives as tool_response (PostToolUse) or error (PostToolUseFailure).

input=$(cat)
tool=$(printf '%s' "$input" | jq -r '.tool_name // empty')
cwd=$(printf '%s' "$input" | jq -r '.cwd // empty')
event=$(printf '%s' "$input" | jq -r '.hook_event_name // empty')

[ -d "$cwd/.infigraph" ] || exit 0

case "$tool" in
  mcp__infigraph__*) ;;
  *) exit 0 ;;
esac

if [ "$event" = "PostToolUseFailure" ]; then
  # A call with a missing argument says nothing about the index; fix and retry it
  printf '%s' "$input" | jq -r '.error // empty | tostring' | grep -q "^Error: missing '" && exit 0
  date +%s > "$cwd/.infigraph/.search-fallback-allowed"
  exit 0
fi

case "$tool" in
  mcp__infigraph__search|mcp__infigraph__search_code|mcp__infigraph__search_symbols|mcp__infigraph__list_files)
    output=$(printf '%s' "$input" | jq -r '.tool_response // empty | tostring')
    # Check for empty results indicators
    if printf '%s' "$output" | grep -qE '(\(0 symbol results, 0 text matches|No results for|No results found|No files (found|indexed)|No symbols (found|indexed)|No matches for)'; then
      date +%s > "$cwd/.infigraph/.search-fallback-allowed"
    fi
    ;;
esac

exit 0
"##;

pub(crate) const EDIT_TRACKER_HOOK_SCRIPT: &str = r#"#!/usr/bin/env bash
# PostToolUse hook for Edit: records file path to allow subsequent Read for line numbers.
# Tracks files that were recently edited so the Read enforcement hook can exempt them.

input=$(cat)
tool=$(echo "$input" | jq -r '.tool_name // empty')

[ "$tool" = "Edit" ] || exit 0

file_path=$(echo "$input" | jq -r '.tool_input.file_path // empty')
[ -z "$file_path" ] && exit 0

tracker_dir="${TMPDIR:-/tmp}/infigraph-edit-tracker"
mkdir -p "$tracker_dir" 2>/dev/null

# Write file path with timestamp — Read hook checks recency
echo "$(date +%s) $file_path" >> "$tracker_dir/recent_edits.log"

# Prune entries older than 5 minutes
now=$(date +%s)
if [ -f "$tracker_dir/recent_edits.log" ]; then
  awk -v cutoff=$((now - 300)) '$1 >= cutoff' "$tracker_dir/recent_edits.log" > "$tracker_dir/recent_edits.tmp" 2>/dev/null
  mv "$tracker_dir/recent_edits.tmp" "$tracker_dir/recent_edits.log" 2>/dev/null
fi

exit 0
"#;

pub(crate) fn install_edit_tracker_hook(home: &std::path::Path) -> Result<()> {
    let hooks_dir = home.join(".claude").join("hooks");
    std::fs::create_dir_all(&hooks_dir)?;

    let hook_path = hooks_dir.join("infigraph-edit-tracker.sh");
    std::fs::write(&hook_path, EDIT_TRACKER_HOOK_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))?;
    }
    println!("  Installed edit tracker hook: {}", hook_path.display());

    let settings_path = home.join(".claude").join("settings.json");
    let mut settings: serde_json::Value = if settings_path.is_file() {
        let content = std::fs::read_to_string(&settings_path)?;
        serde_json::from_str(&content)?
    } else {
        json!({})
    };

    if settings.get("hooks").is_none() {
        settings["hooks"] = json!({});
    }

    let post_tool = settings["hooks"]
        .get("PostToolUse")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    // Check if edit tracker already registered in any PostToolUse entry
    let already_exists = post_tool.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hooks| {
                hooks.iter().any(|h| {
                    h.get("command")
                        .and_then(|c| c.as_str())
                        .map(|c| c.contains("infigraph-edit-tracker"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    });

    if !already_exists {
        // Find existing Edit|Write matcher entry and add our hook, or create new entry
        let mut arr = post_tool;
        let mut added = false;
        for entry in arr.iter_mut() {
            let matcher = entry.get("matcher").and_then(|m| m.as_str()).unwrap_or("");
            if matcher.contains("Edit") {
                if let Some(hooks) = entry.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                    hooks.push(json!({
                        "type": "command",
                        "command": hook_path.to_string_lossy(),
                        "timeout": 5,
                        "async": true
                    }));
                    added = true;
                    break;
                }
            }
        }
        if !added {
            arr.push(json!({
                "matcher": "Edit|Write|NotebookEdit",
                "hooks": [{
                    "type": "command",
                    "command": hook_path.to_string_lossy(),
                    "timeout": 5,
                    "async": true
                }]
            }));
        }
        settings["hooks"]["PostToolUse"] = serde_json::Value::Array(arr);

        let pretty = serde_json::to_string_pretty(&settings)?;
        std::fs::write(&settings_path, pretty)?;
        println!(
            "  Added PostToolUse edit tracker hook to {}",
            settings_path.display()
        );
    } else {
        println!(
            "  Edit tracker hook already configured in {}",
            settings_path.display()
        );
    }

    Ok(())
}

pub(crate) fn install_session_save_hook(home: &std::path::Path) -> Result<()> {
    let hooks_dir = home.join(".claude").join("hooks");
    std::fs::create_dir_all(&hooks_dir)?;

    let save_hook_path = hooks_dir.join("infigraph-session-save.sh");
    std::fs::write(&save_hook_path, SESSION_SAVE_HOOK_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&save_hook_path, std::fs::Permissions::from_mode(0o755))?;
    }

    let reset_hook_path = hooks_dir.join("infigraph-session-reset.sh");
    std::fs::write(&reset_hook_path, SESSION_RESET_HOOK_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&reset_hook_path, std::fs::Permissions::from_mode(0o755))?;
    }

    let start_hook_path = hooks_dir.join("infigraph-session-start.sh");
    std::fs::write(&start_hook_path, SESSION_START_HOOK_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&start_hook_path, std::fs::Permissions::from_mode(0o755))?;
    }

    println!(
        "  Installed session save hook: {}",
        save_hook_path.display()
    );
    println!(
        "  Installed session reset hook: {}",
        reset_hook_path.display()
    );
    println!(
        "  Installed session start hook: {}",
        start_hook_path.display()
    );

    let settings_path = home.join(".claude").join("settings.json");
    let mut settings: serde_json::Value = if settings_path.is_file() {
        let content = std::fs::read_to_string(&settings_path)?;
        serde_json::from_str(&content)?
    } else {
        json!({})
    };

    if settings.get("hooks").is_none() {
        settings["hooks"] = json!({});
    }

    // UserPromptSubmit hook for session save reminder
    let save_hook_entry = json!({
        "matcher": "",
        "hooks": [{
            "type": "command",
            "command": save_hook_path.to_string_lossy(),
            "timeout": 5
        }]
    });

    let user_prompt = settings["hooks"]
        .get("UserPromptSubmit")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let save_exists = user_prompt.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hooks| {
                hooks.iter().any(|h| {
                    h.get("command")
                        .and_then(|c| c.as_str())
                        .map(|c| c.contains("infigraph-session-save"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    });

    let mut settings_changed = false;

    if !save_exists {
        let mut arr = user_prompt;
        arr.push(save_hook_entry);
        settings["hooks"]["UserPromptSubmit"] = serde_json::Value::Array(arr);
        settings_changed = true;
        println!(
            "  Added UserPromptSubmit hook to {}",
            settings_path.display()
        );
    } else {
        println!("  UserPromptSubmit session hook already configured");
    }

    // PostToolUse hook for counter reset
    let reset_hook_entry = json!({
        "matcher": "mcp__infigraph__save_session",
        "hooks": [{
            "type": "command",
            "command": reset_hook_path.to_string_lossy(),
            "timeout": 5,
            "async": true
        }]
    });

    let post_tool = settings["hooks"]
        .get("PostToolUse")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let reset_exists = post_tool.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hooks| {
                hooks.iter().any(|h| {
                    h.get("command")
                        .and_then(|c| c.as_str())
                        .map(|c| c.contains("infigraph-session-reset"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    });

    if !reset_exists {
        let mut arr = post_tool;
        arr.push(reset_hook_entry);
        settings["hooks"]["PostToolUse"] = serde_json::Value::Array(arr);
        settings_changed = true;
        println!(
            "  Added PostToolUse reset hook to {}",
            settings_path.display()
        );
    } else {
        println!("  PostToolUse session reset hook already configured");
    }

    // SessionStart hook for compaction save + startup/resume restore
    let start_hook_entry = json!({
        "hooks": [{
            "type": "command",
            "command": start_hook_path.to_string_lossy(),
            "timeout": 5
        }]
    });

    let session_start = settings["hooks"]
        .get("SessionStart")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let start_exists = session_start.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hooks| {
                hooks.iter().any(|h| {
                    h.get("command")
                        .and_then(|c| c.as_str())
                        .map(|c| c.contains("infigraph-session-start"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    });

    if !start_exists {
        let mut arr = session_start;
        arr.push(start_hook_entry);
        settings["hooks"]["SessionStart"] = serde_json::Value::Array(arr);
        settings_changed = true;
        println!("  Added SessionStart hook to {}", settings_path.display());
    } else {
        println!("  SessionStart session hook already configured");
    }

    if settings_changed {
        let pretty = serde_json::to_string_pretty(&settings)?;
        std::fs::write(&settings_path, pretty)?;
    }

    Ok(())
}

pub(crate) fn install_clear_suggest_hook(home: &std::path::Path) -> Result<()> {
    let hooks_dir = home.join(".claude").join("hooks");
    std::fs::create_dir_all(&hooks_dir)?;

    let hook_path = hooks_dir.join("infigraph-clear-suggest.sh");
    std::fs::write(&hook_path, CLEAR_SUGGEST_HOOK_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))?;
    }
    println!("  Installed clear suggest hook: {}", hook_path.display());

    let settings_path = home.join(".claude").join("settings.json");
    let mut settings: serde_json::Value = if settings_path.is_file() {
        let content = std::fs::read_to_string(&settings_path)?;
        serde_json::from_str(&content)?
    } else {
        json!({})
    };

    if settings.get("hooks").is_none() {
        settings["hooks"] = json!({});
    }

    let hook_entry = json!({
        "hooks": [{
            "type": "command",
            "command": hook_path.to_string_lossy(),
            "timeout": 5
        }]
    });

    let user_prompt = settings["hooks"]
        .get("UserPromptSubmit")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let already_exists = user_prompt.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hooks| {
                hooks.iter().any(|h| {
                    h.get("command")
                        .and_then(|c| c.as_str())
                        .map(|c| c.contains("infigraph-clear-suggest"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    });

    if !already_exists {
        let mut arr = user_prompt;
        arr.push(hook_entry);
        settings["hooks"]["UserPromptSubmit"] = serde_json::Value::Array(arr);
        let pretty = serde_json::to_string_pretty(&settings)?;
        std::fs::write(&settings_path, pretty)?;
        println!(
            "  Added UserPromptSubmit clear-suggest hook to {}",
            settings_path.display()
        );
    } else {
        println!("  UserPromptSubmit clear-suggest hook already configured");
    }

    Ok(())
}

pub(crate) fn install_clear_guard_hook(home: &std::path::Path) -> Result<()> {
    let hooks_dir = home.join(".claude").join("hooks");
    std::fs::create_dir_all(&hooks_dir)?;

    let hook_path = hooks_dir.join("infigraph-clear-guard.sh");
    std::fs::write(&hook_path, CLEAR_GUARD_HOOK_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))?;
    }
    println!("  Installed clear guard hook: {}", hook_path.display());

    let settings_path = home.join(".claude").join("settings.json");
    let mut settings: serde_json::Value = if settings_path.is_file() {
        let content = std::fs::read_to_string(&settings_path)?;
        serde_json::from_str(&content)?
    } else {
        json!({})
    };

    if settings.get("hooks").is_none() {
        settings["hooks"] = json!({});
    }

    let hook_entry = json!({
        "hooks": [{
            "type": "command",
            "command": hook_path.to_string_lossy(),
            "timeout": 5
        }]
    });

    let user_prompt = settings["hooks"]
        .get("UserPromptSubmit")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let already_exists = user_prompt.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hooks| {
                hooks.iter().any(|h| {
                    h.get("command")
                        .and_then(|c| c.as_str())
                        .map(|c| c.contains("infigraph-clear-guard"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    });

    if !already_exists {
        let mut arr = user_prompt;
        arr.push(hook_entry);
        settings["hooks"]["UserPromptSubmit"] = serde_json::Value::Array(arr);
        let pretty = serde_json::to_string_pretty(&settings)?;
        std::fs::write(&settings_path, pretty)?;
        println!(
            "  Added UserPromptSubmit clear-guard hook to {}",
            settings_path.display()
        );
    } else {
        println!("  UserPromptSubmit clear-guard hook already configured");
    }

    Ok(())
}

pub(crate) fn install_session_end_hook(home: &std::path::Path) -> Result<()> {
    let hooks_dir = home.join(".claude").join("hooks");
    std::fs::create_dir_all(&hooks_dir)?;

    let hook_path = hooks_dir.join("infigraph-session-end-save.sh");
    std::fs::write(&hook_path, SESSION_END_SAVE_HOOK_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))?;
    }
    println!("  Installed session-end save hook: {}", hook_path.display());

    let settings_path = home.join(".claude").join("settings.json");
    let mut settings: serde_json::Value = if settings_path.is_file() {
        let content = std::fs::read_to_string(&settings_path)?;
        serde_json::from_str(&content)?
    } else {
        json!({})
    };

    if settings.get("hooks").is_none() {
        settings["hooks"] = json!({});
    }

    let hook_entry = json!({
        "hooks": [{
            "type": "command",
            "command": hook_path.to_string_lossy(),
            "timeout": 10
        }]
    });

    let session_end = settings["hooks"]
        .get("SessionEnd")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let already_exists = session_end.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hooks| {
                hooks.iter().any(|h| {
                    h.get("command")
                        .and_then(|c| c.as_str())
                        .map(|c| c.contains("infigraph-session-end"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    });

    if !already_exists {
        let mut arr = session_end;
        arr.push(hook_entry.clone());
        settings["hooks"]["SessionEnd"] = serde_json::Value::Array(arr);
        let pretty = serde_json::to_string_pretty(&settings)?;
        std::fs::write(&settings_path, pretty)?;
        println!("  Added SessionEnd hook to {}", settings_path.display());
    } else {
        println!("  SessionEnd session-end hook already configured");
    }

    // Also register for PreCompact — the same script handles both events
    // (reads .trigger for PreCompact, .reason for SessionEnd), so pre-compaction
    // context gets the same transcript-backup safety net as session-end does.
    let pre_compact = settings["hooks"]
        .get("PreCompact")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let pre_compact_exists = pre_compact.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hooks| {
                hooks.iter().any(|h| {
                    h.get("command")
                        .and_then(|c| c.as_str())
                        .map(|c| c.contains("infigraph-session-end"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    });

    if !pre_compact_exists {
        let mut arr = pre_compact;
        arr.push(hook_entry);
        settings["hooks"]["PreCompact"] = serde_json::Value::Array(arr);
        let pretty = serde_json::to_string_pretty(&settings)?;
        std::fs::write(&settings_path, pretty)?;
        println!("  Added PreCompact hook to {}", settings_path.display());
    } else {
        println!("  PreCompact session-end hook already configured");
    }

    Ok(())
}

pub(crate) fn install_claude_allowlist(home: &std::path::Path) -> Result<()> {
    let settings_path = home.join(".claude").join("settings.local.json");
    let mut settings: serde_json::Value = if settings_path.is_file() {
        let content = std::fs::read_to_string(&settings_path)?;
        serde_json::from_str(&content).unwrap_or(json!({}))
    } else {
        json!({})
    };

    if settings.get("permissions").is_none() {
        settings["permissions"] = json!({});
    }
    let existing: Vec<String> = settings["permissions"]
        .get("allow")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let existing_set: std::collections::HashSet<&str> =
        existing.iter().map(|s| s.as_str()).collect();
    let mut allow_list = existing.clone();
    let mut added = 0usize;
    for tool in allowed_tools() {
        if !existing_set.contains(tool.as_str()) {
            allow_list.push(tool);
            added += 1;
        }
    }

    if added > 0 {
        settings["permissions"]["allow"] = serde_json::Value::Array(
            allow_list
                .into_iter()
                .map(serde_json::Value::String)
                .collect(),
        );
        if let Some(parent) = settings_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let pretty = serde_json::to_string_pretty(&settings)?;
        std::fs::write(&settings_path, pretty)?;
        println!(
            "  Added {} Infigraph MCP tools to Claude Code allowlist ({})",
            added,
            settings_path.display()
        );
    } else {
        println!(
            "  Claude Code allowlist already up to date ({})",
            settings_path.display()
        );
    }

    Ok(())
}

pub(crate) fn uninstall_claude_allowlist(home: &std::path::Path) -> Result<()> {
    let settings_path = home.join(".claude").join("settings.local.json");
    if !settings_path.is_file() {
        return Ok(());
    }

    let content = std::fs::read_to_string(&settings_path)?;
    let mut settings: serde_json::Value = serde_json::from_str(&content).unwrap_or(json!({}));

    let existing: Vec<String> = settings["permissions"]
        .get("allow")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    let infigraph_tools = allowed_tools();
    let infigraph_set: std::collections::HashSet<&str> =
        infigraph_tools.iter().map(|s| s.as_str()).collect();
    let filtered: Vec<String> = existing
        .into_iter()
        .filter(|s| !infigraph_set.contains(s.as_str()))
        .collect();
    let removed = filtered.len()
        < settings["permissions"]["allow"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0);

    if removed {
        settings["permissions"]["allow"] = serde_json::Value::Array(
            filtered
                .into_iter()
                .map(serde_json::Value::String)
                .collect(),
        );
        let pretty = serde_json::to_string_pretty(&settings)?;
        std::fs::write(&settings_path, pretty)?;
        println!(
            "  Removed Infigraph MCP tools from Claude Code allowlist ({})",
            settings_path.display()
        );
    }

    Ok(())
}

pub(crate) fn install_test_context_sentinel_hook(home: &std::path::Path) -> Result<()> {
    let hooks_dir = home.join(".claude").join("hooks");
    std::fs::create_dir_all(&hooks_dir)?;

    let hook_path = hooks_dir.join("infigraph-test-context-sentinel.sh");
    std::fs::write(&hook_path, TEST_CONTEXT_SENTINEL_HOOK_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))?;
    }
    println!(
        "  Installed test-context sentinel hook: {}",
        hook_path.display()
    );

    let settings_path = home.join(".claude").join("settings.json");
    let mut settings: serde_json::Value = if settings_path.is_file() {
        let content = std::fs::read_to_string(&settings_path)?;
        serde_json::from_str(&content)?
    } else {
        json!({})
    };

    if settings.get("hooks").is_none() {
        settings["hooks"] = json!({});
    }

    let post_tool = settings["hooks"]
        .get("PostToolUse")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let already_exists = post_tool.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hooks| {
                hooks.iter().any(|h| {
                    h.get("command")
                        .and_then(|c| c.as_str())
                        .map(|c| c.contains("infigraph-test-context-sentinel"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    });

    if !already_exists {
        let mut arr = post_tool;
        arr.push(json!({
            "matcher": "mcp__infigraph__generate_test_context",
            "hooks": [{
                "type": "command",
                "command": hook_path.to_string_lossy(),
                "timeout": 5,
                "async": true
            }]
        }));
        settings["hooks"]["PostToolUse"] = serde_json::Value::Array(arr);
        let pretty = serde_json::to_string_pretty(&settings)?;
        std::fs::write(&settings_path, pretty)?;
        println!(
            "  Added PostToolUse test-context sentinel hook to {}",
            settings_path.display()
        );
    } else {
        println!("  Test-context sentinel hook already configured");
    }

    Ok(())
}

pub(crate) fn install_search_fallback_sentinel_hook(home: &std::path::Path) -> Result<()> {
    let hooks_dir = home.join(".claude").join("hooks");
    std::fs::create_dir_all(&hooks_dir)?;

    let hook_path = hooks_dir.join("infigraph-search-fallback-sentinel.sh");
    std::fs::write(&hook_path, SEARCH_FALLBACK_SENTINEL_HOOK_SCRIPT)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))?;
    }
    println!(
        "  Installed search-fallback sentinel hook: {}",
        hook_path.display()
    );

    let settings_path = home.join(".claude").join("settings.json");
    let mut settings: serde_json::Value = if settings_path.is_file() {
        let content = std::fs::read_to_string(&settings_path)?;
        serde_json::from_str(&content)?
    } else {
        json!({})
    };

    if settings.get("hooks").is_none() {
        settings["hooks"] = json!({});
    }

    let post_tool = settings["hooks"]
        .get("PostToolUse")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let already_exists = post_tool.iter().any(|entry| {
        entry
            .get("hooks")
            .and_then(|h| h.as_array())
            .map(|hooks| {
                hooks.iter().any(|h| {
                    h.get("command")
                        .and_then(|c| c.as_str())
                        .map(|c| c.contains("infigraph-search-fallback-sentinel"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    });

    if !already_exists {
        let mut arr = post_tool;
        arr.push(json!({
            "matcher": "mcp__infigraph__search|mcp__infigraph__search_code|mcp__infigraph__search_symbols|mcp__infigraph__list_files",
            "hooks": [{
                "type": "command",
                "command": hook_path.to_string_lossy(),
                "timeout": 5,
                "async": true
            }]
        }));
        settings["hooks"]["PostToolUse"] = serde_json::Value::Array(arr);
        let pretty = serde_json::to_string_pretty(&settings)?;
        std::fs::write(&settings_path, pretty)?;
        println!(
            "  Added PostToolUse search-fallback sentinel hook to {}",
            settings_path.display()
        );
    } else {
        println!("  Search-fallback sentinel hook already configured");
    }

    // Failed infigraph calls fire PostToolUseFailure, not PostToolUse. Checked
    // separately so installs that predate this entry get it on update.
    let post_failure = settings["hooks"]
        .get("PostToolUseFailure")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let failure_exists = post_failure.iter().any(|entry| {
        entry["hooks"].as_array().is_some_and(|hooks| {
            hooks.iter().any(|h| {
                h["command"]
                    .as_str()
                    .is_some_and(|c| c.contains("infigraph-search-fallback-sentinel"))
            })
        })
    });
    if !failure_exists {
        let mut arr = post_failure;
        arr.push(json!({
            "matcher": "mcp__infigraph__.*",
            "hooks": [{
                "type": "command",
                "command": hook_path.to_string_lossy(),
                "timeout": 5
            }]
        }));
        settings["hooks"]["PostToolUseFailure"] = serde_json::Value::Array(arr);
        let pretty = serde_json::to_string_pretty(&settings)?;
        std::fs::write(&settings_path, pretty)?;
        println!(
            "  Added PostToolUseFailure search-fallback sentinel hook to {}",
            settings_path.display()
        );
    }

    Ok(())
}

pub(crate) fn uninstall_hooks(home: &std::path::Path) -> Result<()> {
    let hooks_dir = home.join(".claude").join("hooks");
    for hook_file in &[
        "infigraph-enforce.sh",
        "infigraph-edit-tracker.sh",
        "infigraph-session-save.sh",
        "infigraph-session-reset.sh",
        "infigraph-session-start.sh",
        "infigraph-clear-suggest.sh",
        "infigraph-clear-guard.sh",
        "infigraph-session-end-save.sh",
        "infigraph-test-context-sentinel.sh",
        "infigraph-search-fallback-sentinel.sh",
    ] {
        let hook_path = hooks_dir.join(hook_file);
        if hook_path.exists() {
            std::fs::remove_file(&hook_path)?;
            println!("  Removed hook: {}", hook_path.display());
        }
    }

    let settings_path = home.join(".claude").join("settings.json");
    if settings_path.is_file() {
        let content = std::fs::read_to_string(&settings_path)?;
        if let Ok(mut settings) = serde_json::from_str::<serde_json::Value>(&content) {
            let infigraph_hook = |entry: &serde_json::Value| -> bool {
                entry
                    .get("hooks")
                    .and_then(|h| h.as_array())
                    .map(|hooks| {
                        hooks.iter().any(|h| {
                            h.get("command")
                                .and_then(|c| c.as_str())
                                .map(|c| c.contains("infigraph-"))
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false)
            };
            for event in &[
                "PreToolUse",
                "UserPromptSubmit",
                "PostToolUse",
                "PostToolUseFailure",
                "SessionStart",
                "SessionEnd",
                "PreCompact",
            ] {
                if let Some(arr) = settings["hooks"]
                    .get_mut(*event)
                    .and_then(|v| v.as_array_mut())
                {
                    let before = arr.len();
                    arr.retain(|entry| !infigraph_hook(entry));
                    if arr.len() < before {
                        println!(
                            "  Removed {} hook(s) from {}",
                            event,
                            settings_path.display()
                        );
                    }
                }
            }
            let pretty = serde_json::to_string_pretty(&settings)?;
            std::fs::write(&settings_path, pretty)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn setup_home() -> (TempDir, std::path::PathBuf) {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".claude/hooks")).unwrap();
        std::fs::write(home.join(".claude/settings.json"), "{}").unwrap();
        (tmp, home)
    }

    #[test]
    fn install_enforcement_hook_creates_file_and_settings() {
        let (_tmp, home) = setup_home();
        install_enforcement_hook(&home).unwrap();

        let hook_path = home.join(".claude/hooks/infigraph-enforce.sh");
        assert!(hook_path.exists());

        let content = std::fs::read_to_string(&hook_path).unwrap();
        assert!(content.contains("deny-by-default"));
        assert!(content.contains("search-fallback-allowed"));

        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        let pre_tool = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre_tool.len(), 1);
        assert_eq!(
            pre_tool[0]["matcher"].as_str().unwrap(),
            "Grep|Glob|Bash|Read|Write|Edit|Agent"
        );
    }

    #[test]
    fn install_enforcement_hook_idempotent() {
        let (_tmp, home) = setup_home();
        install_enforcement_hook(&home).unwrap();
        install_enforcement_hook(&home).unwrap();

        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        let pre_tool = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre_tool.len(), 1);
    }

    #[test]
    fn install_edit_tracker_hook_creates_file() {
        let (_tmp, home) = setup_home();
        install_edit_tracker_hook(&home).unwrap();

        assert!(home
            .join(".claude/hooks/infigraph-edit-tracker.sh")
            .exists());

        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        let post_tool = settings["hooks"]["PostToolUse"].as_array().unwrap();
        assert!(post_tool.iter().any(|e| {
            e["hooks"].as_array().unwrap().iter().any(|h| {
                h["command"]
                    .as_str()
                    .unwrap()
                    .contains("infigraph-edit-tracker")
            })
        }));
    }

    #[test]
    fn install_test_context_sentinel() {
        let (_tmp, home) = setup_home();
        install_test_context_sentinel_hook(&home).unwrap();

        assert!(home
            .join(".claude/hooks/infigraph-test-context-sentinel.sh")
            .exists());

        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        let post_tool = settings["hooks"]["PostToolUse"].as_array().unwrap();
        let entry = post_tool
            .iter()
            .find(|e| {
                e["matcher"]
                    .as_str()
                    .map(|m| m.contains("generate_test_context"))
                    .unwrap_or(false)
            })
            .expect("should have test-context matcher");
        assert!(entry["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains("test-context-sentinel"));
    }

    #[test]
    fn install_search_fallback_sentinel() {
        let (_tmp, home) = setup_home();
        install_search_fallback_sentinel_hook(&home).unwrap();

        assert!(home
            .join(".claude/hooks/infigraph-search-fallback-sentinel.sh")
            .exists());

        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        let post_tool = settings["hooks"]["PostToolUse"].as_array().unwrap();
        let entry = post_tool
            .iter()
            .find(|e| {
                e["matcher"]
                    .as_str()
                    .map(|m| m.contains("mcp__infigraph__search"))
                    .unwrap_or(false)
            })
            .expect("should have search fallback matcher");
        assert!(entry["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains("search-fallback-sentinel"));
    }

    #[test]
    fn install_session_hooks() {
        let (_tmp, home) = setup_home();
        install_session_save_hook(&home).unwrap();

        assert!(home
            .join(".claude/hooks/infigraph-session-save.sh")
            .exists());
        assert!(home
            .join(".claude/hooks/infigraph-session-reset.sh")
            .exists());
        assert!(home
            .join(".claude/hooks/infigraph-session-start.sh")
            .exists());

        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        assert!(!settings["hooks"]["UserPromptSubmit"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(!settings["hooks"]["PostToolUse"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(!settings["hooks"]["SessionStart"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn install_session_end_hook_creates_file() {
        let (_tmp, home) = setup_home();
        install_session_end_hook(&home).unwrap();

        assert!(home
            .join(".claude/hooks/infigraph-session-end-save.sh")
            .exists());

        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        assert!(!settings["hooks"]["SessionEnd"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(
            !settings["hooks"]["PreCompact"]
                .as_array()
                .unwrap()
                .is_empty(),
            "PreCompact should get the same transcript-backup hook as SessionEnd, \
             so pre-compaction context isn't lost the same way pre-session-end context is"
        );
    }

    #[test]
    fn install_clear_suggest_hook_creates_file() {
        let (_tmp, home) = setup_home();
        install_clear_suggest_hook(&home).unwrap();

        assert!(home
            .join(".claude/hooks/infigraph-clear-suggest.sh")
            .exists());
    }

    #[test]
    fn install_clear_guard_hook_creates_file() {
        let (_tmp, home) = setup_home();
        install_clear_guard_hook(&home).unwrap();

        assert!(home.join(".claude/hooks/infigraph-clear-guard.sh").exists());
    }

    #[test]
    fn uninstall_removes_all_hook_files() {
        let (_tmp, home) = setup_home();

        install_enforcement_hook(&home).unwrap();
        install_edit_tracker_hook(&home).unwrap();
        install_session_save_hook(&home).unwrap();
        install_clear_suggest_hook(&home).unwrap();
        install_clear_guard_hook(&home).unwrap();
        install_session_end_hook(&home).unwrap();
        install_test_context_sentinel_hook(&home).unwrap();
        install_search_fallback_sentinel_hook(&home).unwrap();

        let hook_files = [
            "infigraph-enforce.sh",
            "infigraph-edit-tracker.sh",
            "infigraph-session-save.sh",
            "infigraph-session-reset.sh",
            "infigraph-session-start.sh",
            "infigraph-clear-suggest.sh",
            "infigraph-clear-guard.sh",
            "infigraph-session-end-save.sh",
            "infigraph-test-context-sentinel.sh",
            "infigraph-search-fallback-sentinel.sh",
        ];
        for f in &hook_files {
            assert!(
                home.join(".claude/hooks").join(f).exists(),
                "{f} should exist after install"
            );
        }

        uninstall_hooks(&home).unwrap();

        for f in &hook_files {
            assert!(
                !home.join(".claude/hooks").join(f).exists(),
                "{f} should be removed"
            );
        }
    }

    #[test]
    fn uninstall_cleans_settings_json() {
        let (_tmp, home) = setup_home();

        install_enforcement_hook(&home).unwrap();
        install_edit_tracker_hook(&home).unwrap();
        install_session_save_hook(&home).unwrap();
        install_clear_guard_hook(&home).unwrap();
        install_session_end_hook(&home).unwrap();
        install_test_context_sentinel_hook(&home).unwrap();
        install_search_fallback_sentinel_hook(&home).unwrap();

        uninstall_hooks(&home).unwrap();

        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();

        for event in &[
            "PreToolUse",
            "PostToolUse",
            "UserPromptSubmit",
            "SessionStart",
            "SessionEnd",
            "PreCompact",
        ] {
            let count = settings["hooks"][event]
                .as_array()
                .map(|a| a.len())
                .unwrap_or(0);
            assert_eq!(count, 0, "{event} should be empty after uninstall");
        }
    }

    #[test]
    fn enforce_script_covers_all_tool_cases() {
        let script = ENFORCE_HOOK_SCRIPT;
        assert!(script.contains("Bash|Grep|Glob|Read)"));
        assert!(script.contains("Agent)"));
        assert!(script.contains("Write|Edit)"));
        assert!(script.contains("search-fallback-allowed"));
        assert!(script.contains("test-context-called"));
    }

    #[test]
    fn search_fallback_sentinel_covers_all_search_tools() {
        let script = SEARCH_FALLBACK_SENTINEL_HOOK_SCRIPT;
        assert!(script.contains("tool_response"));
        assert!(script.contains("mcp__infigraph__search|"));
        assert!(script.contains("mcp__infigraph__search_code|"));
        assert!(script.contains("mcp__infigraph__search_symbols|"));
        assert!(script.contains("mcp__infigraph__list_files"));
    }

    #[test]
    fn session_start_resets_sentinels_on_clear() {
        let script = SESSION_START_HOOK_SCRIPT;
        assert!(script.contains("rm -f \"$cwd/.infigraph/.test-context-called\""));
        assert!(script.contains("rm -f \"$cwd/.infigraph/.search-fallback-allowed\""));
    }

    #[test]
    fn search_fallback_sentinel_registers_for_failures_once() {
        let (_tmp, home) = setup_home();
        install_search_fallback_sentinel_hook(&home).unwrap();
        install_search_fallback_sentinel_hook(&home).unwrap();

        let settings: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        let entries = settings["hooks"]["PostToolUseFailure"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
    }

    /// Runs the hook scripts for real, in an indexed throwaway project.
    #[cfg(unix)]
    mod behavior {
        use super::*;
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;
        use std::process::{Command, Stdio};

        struct Project {
            _dir: TempDir,
            tmp: PathBuf,
            root: PathBuf,
        }

        impl Project {
            fn new() -> Self {
                let dir = TempDir::new().unwrap();
                let tmp = dir.path().canonicalize().unwrap();
                let root = tmp.join("proj");
                for d in ["proj/.infigraph", "proj/src", "proj/build", "bin"] {
                    std::fs::create_dir_all(tmp.join(d)).unwrap();
                }
                for f in [".infigraph/graph", "src/a.rs", "README.md", "logo.png"] {
                    std::fs::write(root.join(f), "").unwrap();
                }
                // The hook is inactive without a running infigraph-mcp
                let pgrep = tmp.join("bin/pgrep");
                std::fs::write(&pgrep, "#!/bin/sh\nexit 0\n").unwrap();
                std::fs::set_permissions(&pgrep, std::fs::Permissions::from_mode(0o755)).unwrap();
                Self {
                    _dir: dir,
                    tmp,
                    root,
                }
            }

            fn run(&self, script: &str, mut event: serde_json::Value) -> String {
                event["cwd"] = json!(self.root);
                event["session_id"] = json!("test");
                let path = std::env::var("PATH").unwrap();
                let path = format!("{}:{path}", self.tmp.join("bin").display());
                let script_path = self.tmp.join("hook.sh");
                std::fs::write(&script_path, script).unwrap();
                let mut child = Command::new("bash")
                    .arg(&script_path)
                    .env("PATH", path)
                    .env("TMPDIR", &self.tmp)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut stdin = child.stdin.take().unwrap();
                stdin.write_all(event.to_string().as_bytes()).unwrap();
                drop(stdin);
                let out = child.wait_with_output().unwrap();
                assert!(out.status.success(), "hook must exit 0");
                String::from_utf8(out.stdout).unwrap()
            }

            /// The denial reason, or None if the call was let through.
            fn denial(&self, tool: &str, input: serde_json::Value) -> Option<String> {
                let event = json!({"tool_name": tool, "tool_input": input});
                let out = self.run(ENFORCE_HOOK_SCRIPT, event);
                if out.is_empty() {
                    return None;
                }
                let out: serde_json::Value = serde_json::from_str(&out).unwrap();
                let decision = &out["hookSpecificOutput"];
                assert_eq!(decision["permissionDecision"], "deny");
                let reason = decision["permissionDecisionReason"].as_str().unwrap();
                Some(reason.to_string())
            }

            fn bash(&self, command: &str) -> Option<String> {
                self.denial("Bash", json!({ "command": command }))
            }
        }

        #[test]
        fn code_searches_are_denied() {
            let p = Project::new();
            for cmd in [
                "rg -n foo",
                "grep -rn foo .",
                "cd src && rg foo",
                "rg foo src 2>/dev/null | head -20",
                "rg -n 'a|b' -g '*.rs'",
                "grep -n 'fn ' src/a.rs",
                "git grep -n foo",
                "find . -name '*.rs'",
            ] {
                assert!(p.bash(cmd).is_some(), "should be denied: {cmd}");
            }
        }

        #[test]
        fn commands_infigraph_cannot_answer_run() {
            let p = Project::new();
            for cmd in [
                "cargo test 2>&1 | grep FAILED",
                "git status && rg foo",
                "git log --grep foo",
                "rg foo README.md",
                "rg foo -g '*.md'",
                "cd /tmp && grep -rn foo .",
                "ssh host 'grep foo /etc/hosts'",
                "cat > notes <<EOF\nrg foo\nEOF",
                "echo 'please grep this'",
                "find . -name '*.log'",
                "find . -name '*.rs' -newer README.md",
                "grep foo build/out.log",
                "rg 'unbalanced",
            ] {
                assert_eq!(p.bash(cmd), None, "should run: {cmd}");
            }
        }

        #[test]
        fn only_whole_reads_of_code_files_are_denied() {
            let p = Project::new();
            let read = |file: PathBuf| p.denial("Read", json!({ "file_path": file }));
            assert!(read(p.root.join("src/a.rs")).is_some());
            assert_eq!(read(p.root.join("README.md")), None);
            assert_eq!(read(p.root.join("logo.png")), None);
            assert_eq!(read(p.tmp.join("elsewhere.rs")), None);
            let partial = json!({"file_path": p.root.join("src/a.rs"), "offset": 1});
            assert_eq!(p.denial("Read", partial), None);
        }

        #[test]
        fn repeating_a_denied_call_runs_it() {
            let p = Project::new();
            let reason = p.bash("rg foo").unwrap();
            assert!(reason.contains("repeat this exact call"));
            assert!(reason.contains("mcp__infigraph__search"));
            assert_eq!(p.bash("rg foo"), None);
            assert!(p.bash("rg bar").is_some(), "other calls are still checked");
        }

        #[test]
        fn failed_or_empty_lookups_open_the_fallback() {
            let empty = "Search: 'x' (0 symbol results, 0 text matches)";
            let found = "Search: 'x' (10 symbol results, 0 text matches)";
            for (event, field, text, opens) in [
                ("PostToolUse", "tool_response", empty, true),
                ("PostToolUse", "tool_response", found, false),
                ("PostToolUseFailure", "error", "Error: query failed", true),
                (
                    "PostToolUseFailure",
                    "error",
                    "Error: missing 'path' argument",
                    false,
                ),
            ] {
                let p = Project::new();
                let mut input = json!({
                    "hook_event_name": event,
                    "tool_name": "mcp__infigraph__search",
                });
                input[field] = json!(text);
                p.run(SEARCH_FALLBACK_SENTINEL_HOOK_SCRIPT, input);
                assert_eq!(p.bash("rg foo").is_none(), opens, "{event}: {text}");
            }
        }
    }
}
