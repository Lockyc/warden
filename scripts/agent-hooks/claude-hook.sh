#!/bin/sh
# Claude Code hook (SessionStart, UserPromptSubmit, Stop): tells warden how to resume this agent
# and what the summary block shows for it. Does nothing outside a Rex terminal (`$REX_BLOCK`).
#
# - SessionStart writes the private APC
#     ESC _ warden1;resume=<base64 of "claude --resume <session_id>"> ESC \
#   which rides Rex's raw data stream to warden's relay, which strips it. Unless the session is
#   only compacting, it also clears the `warden` OSC 7501 records below: a new conversation
#   starts with empty rows, and a resumed one refills them from its transcript.
# - UserPromptSubmit and Stop write OSC 7501 child records of at most 200 characters. Rex keeps
#   each record on the block, and warden reads it from Rex. A prompt, whole, is `warden/asked`,
#   and clears `warden/answered`; a short one (at most three words, 20 characters: "b",
#   "yes, go") is `warden/answered` instead, beside the ask it answers; one that opens with `<`,
#   other than `<paste>`, is Claude Code's own (a background task's `<task-notification>`, a command's output) and
#   writes nothing else. Every prompt clears `warden/needs`. The reply's first line is `warden/said`,
#   until the turn's digest (`digest`, also run on a resume) rewrites it with `warden/topic`,
#   `warden/story`, `warden/asked` and `warden/needs`. Stop also writes `warden/background`, what is still
#   running as the turn ends, which every prompt clears first, and `warden/prompt`, which prompt of
#   the user's the turn follows. Stop and a resume write `warden/cache`, when the prompt cache goes cold. These need `jq`; without it they do nothing.
#
# Prints nothing to stdout (Claude Code adds SessionStart's and UserPromptSubmit's stdout to the
# agent's context) and always exits 0, so a hook failure never blocks the agent. A failure (no
# `jq`, a digest call that failed or came back empty, a tty it couldn't write) is appended to
# `${XDG_STATE_HOME:-~/.local/state}/warden/hook.log` instead.
#
# Claude Code runs a hook in its own session with no controlling terminal, so `/dev/tty` can't be
# opened (and `[ -w /dev/tty ]` is true regardless, mode 666). The agent itself holds the
# terminal, so the hook writes to the tty of `$CLAUDE_PID`, the Claude Code process it runs for.
# A `claude` the agent starts through its own tools (`claude -p` in a script) inherits
# `$REX_BLOCK` but has no tty, so it writes nothing: its session id must never replace the
# agent's resume command, nor its prompts the agent's rows.

input=$(cat)
[ -n "$REX_BLOCK" ] || exit 0

# A top-level string field holding no escapes (an event name, a session id, a source).
field() {
	printf '%s' "$input" | tr -d '\n' |
		sed -n "s/.*\"$1\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p"
}

# Append a failure, `$1`, to the hook log, with the time and the hook event. Best-effort.
hook_log=${XDG_STATE_HOME:-$HOME/.local/state}/warden/hook.log
hooklog() {
	{
		mkdir -p "${hook_log%/*}" &&
			printf '%s %s %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$(field hook_event_name)" "$1" \
				>>"$hook_log"
	} 2>/dev/null
}

[ -n "$CLAUDE_PID" ] || exit 0
tty=$(ps -o tty= -p "$CLAUDE_PID" 2>/dev/null | tr -d ' ')
case $tty in
'' | '??' | '?') exit 0 ;;
esac
esc=$(printf '\033')

# One printf of the whole sequence: one write, so the agent's own output can't split it.
emit() {
	{ printf '%s' "$1" >"/dev/$tty"; } 2>/dev/null || hooklog "couldn't write /dev/$tty"
}

# Record `$1` holding the text on stdin, without control characters or markdown emphasis, at
# most 200 characters: its first non-blank line, or with `$2` = `all`, every line joined. Empty
# text clears the record.
put() {
	b64=$(jq -Rsr --arg all "${2:-}" '
		split("\n")
		| map(gsub("[\\x00-\\x1f\\x7f\\x{80}-\\x{9f}]"; " ") | gsub("\\*\\*|__|`"; "")
			| gsub("\\s+"; " ") | sub("^[#> -]+"; "") | sub(" $"; ""))
		| map(select(length > 0))
		| (if $all == "all" then join(" ") else (first // "") end) | .[:200]
		| @base64' 2>/dev/null)
	if [ -n "$b64" ]; then
		emit "${esc}]7501;id=$1:state=idle:msg=${b64}${esc}\\"
	else
		emit "${esc}]7501;id=$1:state=clear${esc}\\"
	fi
}

# Record `$1` holding the hook input's `$2`, as `put` takes it with `$3`; nothing when that is
# empty.
record() {
	command -v jq >/dev/null 2>&1 || {
		hooklog "no jq on PATH: the rows stay empty"
		return 0
	}
	text=$(printf '%s' "$input" | jq -r --arg k "$2" '.[$k] // ""' 2>/dev/null)
	[ -n "$text" ] || return 0
	printf '%s' "$text" | put "$1" "${3:-}"
}

# The digest of the turn just ended: a background Haiku call over the user's last message, the
# message it answers, the first two replies to it and the last five (with, at Stop, the reply
# that may not be in the file yet), that rewrites `warden/topic` and
# `warden/story` (each fed its previous value, kept per session in `story_dir` so a resume
# carries it: the topic held unless the session's aim changes, the story merged with these
# turns), `warden/asked` (a short reply read against the question it answers, so `warden/answered`
# clears), `warden/said` and `warden/needs`. A prompt sent before it lands replaces its token,
# and the stale digest is dropped. Needs `claude` and `jq`; `WARDEN_DIGEST=0` turns it off.
DIGEST_PROMPT='You write the status lines a terminal multiplexer shows under a coding agent'"'"'s pane, for a user glancing across many agents. From the conversation excerpt, fill:
topic: the session'"'"'s overarching aim, 2 to 6 words, no trailing period: the name the user knows this tab by. Name the subject of the work (the meeting, the feature, the bug), never a step the agent took along the way (a check, a review, a sweep, an upload) and never its latest thread. When the opening message is only an id or a link, take the subject from what the agent found there. Keep the Previous topic at the top of the excerpt word for word unless the story shows the aim of the whole session has changed, or it names a step rather than a subject.
story: the threads this whole session has covered, oldest first, joined by " · ", each 2 to 6 words followed by its state: ✓ done, … under way, ⏸ parked or deferred. Start from the Previous story at the top of the excerpt: keep every thread in it, update their states, merge a turn into the thread it continues, and append new threads. At most 140 characters; past that, fold the oldest done threads together, never drop the newest.
asked: what the user'"'"'s last message asks for, at most 90 characters, in their terms. When it is a short reply (a letter, "yes", "do it"), it answers the question in the Agent message just before it, never one in a later message: say what that choice meant.
said: what the agent did or found in its last reply, at most 110 characters, outcome first.
needs: the decision or input the agent is waiting on from the user, at most 90 characters, naming the options it offered; an empty string when it needs nothing.
Plain text, no markdown, no quotes around values.'
DIGEST_SCHEMA='{"type":"object","properties":{"topic":{"type":"string"},"story":{"type":"string"},"asked":{"type":"string"},"said":{"type":"string"},"needs":{"type":"string"}},"required":["topic","story","asked","said","needs"]}'
digest_dir=${TMPDIR:-/tmp}/warden-digest
story_dir=${XDG_STATE_HOME:-$HOME/.local/state}/warden/story

digest() {
	[ "${WARDEN_DIGEST:-1}" != 0 ] || return 0
	command -v jq >/dev/null 2>&1 && command -v claude >/dev/null 2>&1 || return 0
	sid=$(field session_id)
	path=$(field transcript_path)
	[ -n "$sid" ] && [ -r "$path" ] || return 0
	mkdir -p "$digest_dir" 2>/dev/null || return 0
	token="$$.$(date +%s)"
	printf '%s' "$token" >"$digest_dir/$sid" 2>/dev/null || return 0
	last=$(printf '%s' "$input" | jq -r '.last_assistant_message // ""' 2>/dev/null)
	excerpt=$(jq -rn --arg last "$last" "$KIND"' [inputs
			| (.message.content // null) as $c
			| if .type == "user" and (.isMeta | not) and ($c | type) == "string"
				and ($c | kind) != "skip" then {who: "User", text: $c}
			elif .type == "assistant" and ($c | type) == "array" then
				([$c[] | select(.type == "text") | .text] | join("\n")) as $t
				| if $t == "" then empty else {who: "Agent", text: $t} end
			else empty end] as $file
		| ([$file[] | select(.who == "User")] | first) as $first
		| (if $last == "" then $file
			else ($file | if .[-1] == {who: "Agent", text: $last} then .[:-1] else . end)
				+ [{who: "Agent", text: $last}]
			end) as $m
		| ($m | map(.who) | rindex("User")) as $u
		| if $u == null then $m[-8:]
			else $m[([$u - 1, 0] | max):$u + 1]
				+ ($m[$u + 1:] | if length > 7 then .[:2] + .[-5:] else . end)
			end
		| if .[-1].who == "Agent" then .[-1].who = "Agent, last reply" else . end
		| (if $first then "The conversation opened with: \($first.text[:400])\n\n" else "" end)
			+ (map("\(.who): \(.text | if length > 1500 then .[:700] + " … " + .[-700:] else . end)")
				| join("\n\n"))' "$path" 2>/dev/null)
	[ -n "$excerpt" ] || return 0
	# A fork's transcript is rewritten under its own session id but keeps its messages' uuids, so
	# `root/<first message uuid>` names the session that started the line, and a fork's first
	# digest carries on from that session's story and topic.
	root=$story_dir/root/$(jq -rn 'first(inputs | .uuid // empty)' "$path" 2>/dev/null)
	from=$(cat "$root" 2>/dev/null)
	story=$(cat "$story_dir/$sid" 2>/dev/null || cat "$story_dir/$from" 2>/dev/null)
	topic=$(cat "$story_dir/topic/$sid" 2>/dev/null || cat "$story_dir/topic/$from" 2>/dev/null)
	excerpt="Previous topic: ${topic:-(none)}
Previous story: ${story:-(none)}

$excerpt"
	(
		cd / || exit 0
		out=$(printf '%s' "$excerpt" | env -u REX_BLOCK CLAUDE_CODE_DISABLE_CLAUDE_MDS=1 \
			claude -p --model haiku --no-session-persistence --tools "" --strict-mcp-config \
			--setting-sources "" --settings '{"disableAllHooks":true}' \
			--system-prompt "$DIGEST_PROMPT" --output-format json --json-schema "$DIGEST_SCHEMA" \
			2>/dev/null) || {
			hooklog "digest: claude -p failed (exit $?)"
			exit 0
		}
		[ "$(cat "$digest_dir/$sid" 2>/dev/null)" = "$token" ] || exit 0
		d=$(printf '%s' "$out" | jq -c '.structured_output // empty' 2>/dev/null)
		[ -n "$d" ] || {
			hooklog "digest: no structured_output in claude's answer"
			exit 0
		}
		# Oldest first, so an over-long story loses its oldest threads, never the one under way;
		# an empty answer keeps the previous story.
		s=$(printf '%s' "$d" | jq -r '.story // "" | gsub("\\s+"; " ")
			| if length > 160 then .[-160:] | sub("^[^·]*· ?"; "") else . end')
		[ -n "$s" ] || s=$story
		t=$(printf '%s' "$d" | jq -r '.topic // ""')
		[ -n "$t" ] || t=$topic
		mkdir -p "$story_dir/root" "$story_dir/topic"
		[ -z "$s" ] || printf '%s' "$s" >"$story_dir/$sid"
		[ -z "$t" ] || printf '%s' "$t" >"$story_dir/topic/$sid"
		[ -e "$root" ] || [ "${root%/}" = "$story_dir/root" ] || printf '%s' "$sid" >"$root"
		printf '%s' "$s" | put warden/story
		printf '%s' "$t" | put warden/topic
		for k in asked said needs; do
			printf '%s' "$d" | jq -r --arg k "$k" '.[$k] // ""' | put "warden/$k"
		done
		emit "${esc}]7501;id=warden/answered:state=clear${esc}\\"
	) </dev/null >/dev/null 2>&1 &
}

# Record `warden/background`: the hook input's `background_tasks` (what is still running as the
# turn ends) counted by kind, "2 shells · 1 agent"; none clears it.
background() {
	command -v jq >/dev/null 2>&1 || return 0
	printf '%s' "$input" | jq -r '[.background_tasks[]? | .type
		| {shell: "shell", subagent: "agent", monitor: "monitor", workflow: "workflow",
			teammate: "teammate"}[.] // "task"]
		| group_by(.) | map("\(length) \(.[0])\(if length > 1 then "s" else "" end)")
		| join(" · ")' 2>/dev/null | put warden/background
}

# Record `warden/cache`: when the conversation's prompt cache goes cold, in epoch seconds — the
# last main-thread request (the transcript's last user line, which sent it) plus the TTL its
# calls write (`usage.cache_creation`'s 1h or 5m bucket). Neither found clears it.
cache() {
	command -v jq >/dev/null 2>&1 || return 0
	path=$(field transcript_path)
	[ -r "$path" ] || return 0
	tail -n 500 "$path" | jq -rn 'reduce (inputs | select(.isSidechain != true)) as $l ({};
		if $l.type == "user" then .at = $l.timestamp
		elif $l.type == "assistant" then
			($l.message.usage.cache_creation // {}) as $c
			| if ($c.ephemeral_1h_input_tokens // 0) > 0 then .ttl = 3600
			elif ($c.ephemeral_5m_input_tokens // 0) > 0 then .ttl = 300
			else . end
		else . end)
		| if .at and .ttl then (.at | sub("\\.[0-9]+Z$"; "Z") | fromdateiso8601) + .ttl | tostring
		else "" end' 2>/dev/null | put warden/cache
}

# Record `warden/prompt`: the id of the user's own last prompt, which a turn woken by a subagent,
# a task or a wakeup (`promptSource` "system") carries on. warden banners one finish per id.
# Written at Stop, as the transcript holds no prompt until its turn runs, and before Claude
# Code's own record of the finish.
user_prompt() {
	command -v jq >/dev/null 2>&1 || return 0
	path=$(field transcript_path)
	[ -r "$path" ] || return 0
	jq -rn "$KIND"' reduce (inputs | select(.type == "user" and .isSidechain != true and .isMeta != true
			and .promptSource != "system" and (.message.content | type) == "string"
			and (.message.content | kind) != "skip")) as $l
		(""; $l.promptId // $l.uuid // "")' "$path" 2>/dev/null | put warden/prompt
}

# What a prompt is: `skip` (Claude Code's own, or blank), `answer` (short) or `ask`. A prompt
# that opens with `<paste>` is the user's own: pasted text comes wrapped in that tag.
KIND='def kind: (gsub("\\s+"; " ") | ltrimstr(" ") | rtrimstr(" ")) as $p
	| if $p == "" or (($p | startswith("<")) and ($p | startswith("<paste>") | not)) then "skip"
	elif ($p | length) <= 20 and ($p | split(" ") | length) <= 3 then "answer"
	else "ask" end;'

# Record the hook input's `prompt` as an ask or an answer, as `kind` sorts it.
prompt() {
	command -v jq >/dev/null 2>&1 || return 0
	# Any prompt starts a turn, Claude Code's own included: the last turn's background count,
	# which tells warden the turn has ended, waits for this turn's Stop.
	emit "${esc}]7501;id=warden/background:state=clear${esc}\\"
	# What the last turn waited on is this turn's Stop to say again, so a digest still running
	# for the last turn is stale.
	rm -f "$digest_dir/$(field session_id)" 2>/dev/null
	emit "${esc}]7501;id=warden/needs:state=clear${esc}\\"
	kind=$(printf '%s' "$input" | jq -r "$KIND"' .prompt // "" | kind' 2>/dev/null)
	[ "$kind" = skip ] && return 0
	case $kind in
	ask)
		record warden/asked prompt all
		emit "${esc}]7501;id=warden/answered:state=clear${esc}\\"
		;;
	answer) record warden/answered prompt ;;
	esac
}

case $(field hook_event_name) in
SessionStart)
	[ "$(field source)" = compact ] || emit "${esc}]7501;id=warden:state=clear${esc}\\"
	id=$(field session_id)
	[ -n "$id" ] || exit 0
	b64=$(printf 'claude --resume %s' "$id" | base64 | tr -d '\n')
	apc="${esc}_warden1;resume=${b64}${esc}\\"
	emit "$apc"
	# Again ~2s later: warden types the agent when it creates the window and attaches the relay
	# after, so a first write that lands before the relay streams reaches only Rex's screen
	# state, which the relay's snapshot doesn't carry. A repeat is a no-op for warden. Detached
	# from every pipe Claude Code holds, so the hook returns now.
	(
		sleep 2
		printf '%s' "$apc" >"/dev/$tty"
	) </dev/null >/dev/null 2>&1 &
	# A resumed conversation (a woken agent: a new block, with no records) takes its rows from
	# its transcript: the last ask, any answer after it, and the last reply's text.
	path=$(field transcript_path)
	if [ "$(field source)" = resume ] && [ -r "$path" ] && command -v jq >/dev/null 2>&1; then
		hook_input=$input
		input=$(jq -cn "$KIND"' reduce inputs as $l ({};
			($l.message.content // null) as $c
			| if $l.type == "user" and ($l.isMeta | not) and ($c | type) == "string" then
				($c | kind) as $k
				| if $k == "ask" then .prompt = $c | del(.answer)
				elif $k == "answer" then .answer = $c
				else . end
			elif $l.type == "assistant" and ($c | type) == "array" then
				([$c[] | select(.type == "text") | .text] | join("\n")) as $t
				| if $t == "" then . else .last_assistant_message = $t end
			else . end)' "$path" 2>/dev/null) || exit 0
		record warden/asked prompt all
		record warden/answered answer
		record warden/said last_assistant_message
		input=$hook_input
		cache
		digest
	fi
	;;
UserPromptSubmit) prompt ;;
Stop)
	user_prompt
	record warden/said last_assistant_message
	background
	cache
	digest
	;;
esac
exit 0
