#!/bin/sh
# Runs with a cleared environment and uses only shell builtins. Record input
# verbatim for structural JSON assertions in Rust.
set -eu
log=${0%/*}
IFS= read -r mode < "$log/mode"
pwd -P > "$log/cwd"
printf '%s\n' "$$" > "$log/pid"
printf '%s\n' "$@" > "$log/args"
: > "$log/input"

session=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --session-id=*|--resume=*) session=${1#*=} ;;
        --session-id|--resume) shift; session=$1 ;;
    esac
    shift
done
[ -n "$session" ]

receive() {
    IFS= read -r line || exit 0
    printf '%s\n' "$line" >> "$log/input"
}
ack() {
    printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$1"
}
result() {
    printf '{"type":"result","subtype":"success","is_error":false,"session_id":"%s"}\n' "$session"
}
stream_text() {
    printf '{"type":"stream_event","session_id":"%s","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}\n' "$session"
    for chunk in "$@"; do
        printf '{"type":"stream_event","session_id":"%s","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"%s"}}}\n' "$session" "$chunk"
    done
    printf '{"type":"stream_event","session_id":"%s","event":{"type":"content_block_stop","index":0}}\n' "$session"
}

receive
ack initialize
receive
printf '{"type":"system","subtype":"init","session_id":"%s","model":"reported-model"}\n' "$session"
case "$mode" in
    new)
        stream_text 'Hel' 'lo'
        printf '{"type":"assistant","session_id":"%s","message":{"role":"assistant","content":[{"type":"text","text":"Hello"},{"type":"tool_use","id":"toolu_read","name":"Read","input":{"file_path":"example.txt"}}]}}\n' "$session"
        printf '%s\n' '{"type":"control_request","request_id":"permission-1","request":{"subtype":"can_use_tool","tool_name":"Read","tool_use_id":"toolu_read","input":{"file_path":"example.txt"}}}'
        receive
        printf '{"type":"user","session_id":"%s","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_read","is_error":true,"content":"Permission denied"}]}}\n' "$session"
        result
        ;;
    resume)
        stream_text 'Resumed'
        result
        ;;
    cancel)
        stream_text 'Started'
        receive
        ack interrupt
        result
        # A second prompt must receive its own text and result, not the cancelled turn's result.
        receive
        stream_text 'Recovered'
        result
        ;;
    error)
        printf '{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"%s","errors":["test-secret-do-not-expose"],"result":"test-secret-do-not-expose"}\n' "$session"
        ;;
esac
# The hang mode deliberately never sends a result. All modes stay alive until closed.
while IFS= read -r line; do :; done
