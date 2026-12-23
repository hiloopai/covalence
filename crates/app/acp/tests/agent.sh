# An ACP v1 agent that answers one prompt with an update and a result.
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
echo "agent started" >&2
while read -r line; do
    id=$(printf '%s' "$line" | sed 's/.*"id":\([^,}]*\).*/\1/')
    case $line in
    *'"method":"initialize"'*) reply '{"protocolVersion":1}' ;;
    *'"method":"session/new"'*) reply '{"sessionId":"one"}' ;;
    *'"method":"session/prompt"'*)
        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"one","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hello"}}}}'
        reply '{"stopReason":"end_turn"}'
        ;;
    esac
done
