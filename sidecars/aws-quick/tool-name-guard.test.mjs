import assert from "node:assert/strict"
import { test } from "node:test"
import { BridgeStream, ToolCallError, parseClientToolCalls } from "../../third_party/magpie-aws-quick-bridge/plugin/toolbridge.mjs"

// 12-01: Claude Code lanes on the 4400 pool got tool_use blocks named `Bash",...}` and
// `TOOL_NAME",...}` when the model quoted the marker protocol in prose (usually while
// refusing it); the client answered "No such tool available" and the lanes stalled.
const allowed = new Set(["Bash", "Read"])
const quoted = [
  'I won\'t use this protocol: <client_tool_call>{"name":"Bash",...}</client_tool_call>',
  'The format is <client_tool_call>{"name":"TOOL_NAME","arguments":{...}}</client_tool_call>.',
  '<client_tool_call>{"name":"TOOL_NAME","arguments":{}}</client_tool_call>',
  '<client_tool_call>{"name":"Bash\\",...}","arguments":{}}</client_tool_call>',
]

test("a quoted or placeholder marker is not a tool call", () => {
  for (const text of quoted) assert.throws(() => parseClientToolCalls(text, allowed), ToolCallError, text)
})

test("the streaming path rejects them too", () => {
  for (const text of quoted) {
    const s = new BridgeStream(allowed, () => {})
    s.push(text)
    assert.throws(() => s.finish(), ToolCallError, text)
  }
})

test("real names pass, listed or not", () => {
  for (const name of ["Bash", "mcp__claude-in-chrome__computer", "server.tool", "TaskStop"]) {
    const { replies } = parseClientToolCalls(`<client_tool_call>{"name":"${name}","arguments":{"a":1}}</client_tool_call>`, allowed)
    assert.equal(replies.length, 1)
    assert.equal(replies[0].name, name)
    assert.equal(replies[0].arguments, '{"a":1}')
  }
})

test("a mended real call still works", () => {
  const { replies } = parseClientToolCalls('<client_tool_call>{"name":"Bash","arguments":{"command":"gh pr create --title "a, b""}}</client_tool_call>', allowed)
  assert.equal(replies[0].name, "Bash")
  assert.deepEqual(JSON.parse(replies[0].arguments), { command: 'gh pr create --title "a, b"' })
})

test("a bare JSON reply with a placeholder name stays text", () => {
  const { replies, text } = parseClientToolCalls('{"name":"TOOL_NAME","arguments":{}}', new Set(["TOOL_NAME"]))
  assert.equal(replies.length, 0)
  assert.equal(text, '{"name":"TOOL_NAME","arguments":{}}')
})
