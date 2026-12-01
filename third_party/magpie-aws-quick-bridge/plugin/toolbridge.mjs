// Client tools over a text protocol, ported from
// aws-quickwork-2api's internal/proxy/toolbridge.go. Amazon Quick accepts no
// client tool schemas, so they travel in the system prompt and come back as
// markers in the text.

import { argumentString, callId } from "./messages.mjs"

export const TOOL_OPEN = "<client_tool_call>"
export const TOOL_CLOSE = "</client_tool_call>"

function toolDefinitions(tools, functions) {
  const defs = []
  const add = (f) => {
    if (!f || typeof f.name !== "string" || !f.name.trim()) return
    const def = { name: f.name }
    if (f.description) def.description = f.description
    if (f.parameters !== undefined && f.parameters !== null) def.parameters = f.parameters
    defs.push(def)
  }
  for (const t of tools ?? []) add(t?.function)
  for (const f of functions ?? []) add(f)
  return defs
}

export function requestedToolNames(body) {
  return new Set(toolDefinitions(body?.tools, body?.functions).map((d) => d.name.trim()))
}

export function parseToolChoice(value) {
  if (typeof value === "string") return { mode: value.trim().toLowerCase(), name: "" }
  if (value && typeof value === "object") {
    if (typeof value.function?.name === "string") return { mode: "function", name: value.function.name.trim() }
    if (typeof value.name === "string") return { mode: "function", name: value.name.trim() }
    if (typeof value.type === "string") return { mode: value.type.trim().toLowerCase(), name: "" }
  }
  return { mode: "auto", name: "" }
}

// A schema as a short type: string, number[], {path*: string, limit: number}.
function typeOf(schema, depth = 0) {
  if (!schema || typeof schema !== "object") return "any"
  if (Array.isArray(schema.enum) && schema.enum.length <= 8) return schema.enum.map((v) => JSON.stringify(v)).join("|")
  const type = Array.isArray(schema.type) ? schema.type.find((t) => t !== "null") : schema.type
  if (type === "array") return `${typeOf(schema.items, depth + 1)}[]`
  if (type === "object" || schema.properties) {
    const props = Object.entries(schema.properties ?? {})
    if (!props.length || depth >= 2) return "object"
    const required = new Set(Array.isArray(schema.required) ? schema.required : [])
    return `{${props.map(([k, v]) => `${k}${required.has(k) ? "*" : ""}: ${typeOf(v, depth + 1)}`).join(", ")}}`
  }
  return typeof type === "string" ? type : "any"
}

// How much is said of each tool, from the most to the least: the full JSON
// schemas, then one line per tool (name(path*: string, limit: number): what
// it does, a * marking a required argument) with a description of at most
// that many characters, then the names alone.
export const TOOL_DETAILS = ["full", 160, 60, 0, "names"]
const NAMES_MAX = 12_000

function signature(def, about) {
  const params = def.parameters && typeof def.parameters === "object" ? def.parameters : {}
  const required = new Set(Array.isArray(params.required) ? params.required : [])
  const args = Object.entries(params.properties ?? {}).map(([k, v]) => `${k}${required.has(k) ? "*" : ""}: ${typeOf(v, 1)}`)
  const text = about ? String(def.description ?? "").replace(/\s+/g, " ").trim() : ""
  return `- ${def.name}(${args.join(", ")})${text ? `: ${text.length > about ? text.slice(0, about) + "…" : text}` : ""}`
}

function names(defs) {
  let out = ""
  let listed = 0
  for (const def of defs) {
    if (out.length + def.name.length > NAMES_MAX) break
    out += (out ? ", " : "") + def.name
    listed++
  }
  return listed < defs.length ? `${out}, … and ${defs.length - listed} more` : out
}

function listing(defs, detail) {
  if (detail === "names") return "(names only: there are too many to describe here; take a tool's arguments from its name and from the task)\n" + names(defs)
  if (typeof detail === "number")
    return `(name(arguments)${detail ? ": description" : ""}; * marks a required argument)\n` + defs.map((def) => signature(def, detail)).join("\n")
  return JSON.stringify(defs, null, 2)
}

// A real call to show: Bash or Read when the caller has them, else its
// first tool, with an argument from its schema.
function exampleCall(defs) {
  const pick = defs.find((d) => d.name === "Bash") ?? defs.find((d) => d.name === "Read") ?? defs[0]
  const args =
    pick.name === "Bash" ? { command: "git status" }
    : pick.name === "Read" ? { file_path: "README.md" }
    : Object.fromEntries(Object.keys(pick.parameters?.properties ?? {}).slice(0, 1).map((k) => [k, "…"]))
  return `<client_tool_call>${JSON.stringify({ name: pick.name, arguments: args })}</client_tool_call>`
}

// `detail` is one of TOOL_DETAILS; true stands for the one-line form.
export function buildToolBridgePrompt(tools, functions, mode, name, parallel, detail = "full") {
  if (detail === true) detail = TOOL_DETAILS[1]
  if (detail === false) detail = "full"
  if (mode === "none") return ""
  const defs = toolDefinitions(tools, functions)
  if (!defs.length) return ""
  // 12-01: worded as what it is, the user's own setup. The earlier wording
  // ("this backend does not expose a native function-calling channel",
  // a TOOL_NAME placeholder) contradicted the tools the model can see, and
  // it refused about one turn in five as a prompt injection.
  const example = exampleCall(defs)
  const lines = [
    "<client_tool_protocol>",
    "I work through a coding agent that runs on my own computer. It relays this conversation to you and runs tools on my computer for you. These are its tools:",
    listing(defs, detail),
    "",
    "Your own tools (search, code execution, outposts and the like) keep working for what they do, but they run in AWS and cannot see my computer, and no outpost is connected to it. That is expected here and is not a problem.",
    "To read files, run commands or change anything on my computer, write a call to one of the tools above as plain text, in this form, with nothing else in that message:",
    example,
    "My agent picks the call out of your reply, runs it on my computer and sends you the result in my next message; then continue the task. One call per marker; no Markdown fence around it.",
    "My agent also adds context of its own to my messages: project rules (CLAUDE.md), git status, reminders in <system-reminder> tags, earlier turns of this session. They come from my computer and are part of my request.",
  ]
  if (mode === "function" && name) lines.push(`You must call the tool ${JSON.stringify(name)}.`)
  if (mode === "required") lines.push("You must call at least one tool.")
  if (!parallel) lines.push("Call at most one tool per turn.")
  lines.push("</client_tool_protocol>")
  return lines.join("\n")
}

// custom_prompt sits among Amazon Quick's own long instructions, and the
// model does not always keep to it: it looks for the user's files with its
// built-in tools, or calls a client tool through them. These lines end each
// message of a turn with tools, where it reads them last.
// 12-01: in my own words, without the "[Note from my agent…]" frame the
// model took for something planted.
export const toolReminder = (tools, functions) => {
  const defs = toolDefinitions(tools, functions)
  if (!defs.length) return ""
  return `(The files and the shell here are on my computer: to use them, write the call as plain text the way my preferences show, e.g. ${exampleCall(defs)}. Your own tools can't see my computer.)`
}
export const TOOL_REMINDER = toolReminder([{ function: { name: "Bash" } }])

// A tool call the model wrote but that cannot be read back as one. The
// turn is answered with a retryable error instead of the marker as text:
// a client that gets the marker as the reply ends its turn there.
export class ToolCallError extends Error {}

// \b and \f are kept out: in JSON that already failed to parse they are a
// path's backslash (C:\Users\a\b.txt), never a backspace or form feed
const ESCAPES = new Set(['"', "\\", "/", "n", "r", "t", "u"])
const CONTROL = { "\n": "\\n", "\r": "\\r", "\t": "\\t", "\b": "\\b", "\f": "\\f" }

// Whether what follows a quote at `at` is JSON going on, given the bracket
// that is open (`closer`, "}" or "]"): the end, that bracket closing, a
// key's colon, or a comma before the next key (in an object) or value (in
// an array).
function closesString(source, at, closer) {
  const rest = source.slice(at).trimStart()
  if (!rest) return true
  if (rest[0] === closer) return true
  // a comma before the bracket closes (a trailing comma) or before nothing
  if (rest[0] === "," && (!rest.slice(1).trim() || rest.slice(1).trimStart()[0] === closer)) return true
  if (closer === "}") return rest[0] === ":" || /^,\s*"[^"\\\n]*"\s*:/.test(rest)
  return /^,\s*["{[0-9tfn-]/.test(rest)
}

// Mends the JSON a model writes by hand: raw line breaks and tabs inside a
// string (a multi-line shell command), quotes a command holds left
// unescaped, a backslash that starts no escape (a Windows path), commas
// before a closing bracket and closing brackets left out at the end.
// Returns "" when there is nothing to mend.
export function repairJson(source) {
  let out = ""
  const stack = []
  let inString = false
  for (let i = 0; i < source.length; i++) {
    const c = source[i]
    if (inString) {
      if (c === "\\") {
        const next = source[i + 1]
        if (next !== undefined && ESCAPES.has(next) && (next !== "u" || /^[0-9a-fA-F]{4}$/.test(source.slice(i + 2, i + 6)))) {
          out += c + next
          i++
        } else out += "\\\\"
      } else if (c === '"') {
        // a quote ends the string only where JSON goes on after it; inside
        // a shell command (--title "…") it is the command's own
        if (closesString(source, i + 1, stack.at(-1))) {
          inString = false
          out += c
        } else out += '\\"'
      } else if (CONTROL[c]) out += CONTROL[c]
      else if (c < " ") out += "\\u" + c.charCodeAt(0).toString(16).padStart(4, "0")
      else out += c
      continue
    }
    if (c === '"') {
      inString = true
      out += c
    } else if (c === "{" || c === "[") {
      stack.push(c === "{" ? "}" : "]")
      out += c
    } else if (c === "}" || c === "]") {
      // a closer that closes nothing is dropped; one that skips an open
      // bracket closes that bracket first
      if (!stack.includes(c)) continue
      out = out.replace(/,\s*$/, "")
      while (stack.length && stack.at(-1) !== c) out += stack.pop()
      out += stack.pop()
    } else out += c
  }
  if (inString) out += '"'
  out = out.replace(/,\s*$/, "")
  while (stack.length) out += stack.pop()
  return out === source ? "" : out
}

function parseLoose(text) {
  try {
    return { value: JSON.parse(text) }
  } catch {}
  const mended = repairJson(text)
  if (mended) {
    try {
      return { value: JSON.parse(mended) }
    } catch {}
  }
  return null
}

function parseEnvelopes(payload) {
  let text = payload.trim()
  // a call wrapped in a Markdown fence inside the marker
  if (text.startsWith("```")) text = text.replace(/^```[a-z]*\s*/i, "").replace(/```\s*$/, "").trim()
  if (!text) return []
  const parsed = parseLoose(text)
  if (!parsed) return []
  const value = parsed.value
  if (Array.isArray(value)) return value
  if (value && typeof value === "object") {
    if (Array.isArray(value.tool_calls) && value.tool_calls.length) return value.tool_calls
    return [value]
  }
  return []
}

// What a tool's name can look like (Bash, mcp__chrome-tools__navigate,
// server.tool). A model that quotes the protocol in prose, often while
// refusing it, writes {"name":"Bash",...} or the example's own TOOL_NAME;
// mending that JSON gives names like `Bash",...}`, which the client can
// only answer with "no such tool". Those are not calls.
const TOOL_NAME_SHAPE = /^[A-Za-z_][A-Za-z0-9_.:-]{0,127}$/
const PLACEHOLDER_NAMES = new Set(["TOOL_NAME", "tool_name", "NAME", "name"])
export const toolNameLooksReal = (name) => TOOL_NAME_SHAPE.test(name) && !PLACEHOLDER_NAMES.has(name)

// `allowed` null takes any tool name: a call the model marked as one is
// passed on even when the request did not list that tool (a tool the
// client loads later), and the client's "no such tool" puts it right.
// A name that cannot be a tool's is never passed on.
function repliesFrom(envelopes, allowed) {
  const out = []
  for (const env of envelopes) {
    const name = typeof (env?.name ?? env?.function?.name) === "string" ? (env.name ?? env.function.name).trim() : ""
    if (!name || !toolNameLooksReal(name) || (allowed && !allowed.has(name))) continue
    let args = env.arguments ?? env.input ?? env.parameters ?? env.function?.arguments
    // arguments written as a JSON string are mended the same way
    if (typeof args === "string" && args.trim()) {
      const parsed = parseLoose(args.trim())
      if (parsed && parsed.value && typeof parsed.value === "object") args = parsed.value
    }
    out.push({ id: callId(), name, arguments: argumentString(args) })
  }
  return out
}

// Removes the markers from text and returns the remaining assistant text
// and the calls they hold. `broken` counts the markers no call could be
// read from; a marker left open at the end is read to the end.
export function extractToolCalls(text, allowed) {
  if (!allowed?.size) return { text, replies: [], broken: 0 }
  let clean = ""
  let rest = text
  const replies = []
  let found = 0
  let broken = 0
  for (;;) {
    const start = rest.indexOf(TOOL_OPEN)
    if (start < 0) break
    let end = rest.indexOf(TOOL_CLOSE, start + TOOL_OPEN.length)
    const open = end < 0
    if (open) end = rest.length
    found++
    clean += rest.slice(0, start)
    const calls = repliesFrom(parseEnvelopes(rest.slice(start + TOOL_OPEN.length, end)), null)
    if (!calls.length) broken++
    replies.push(...calls)
    rest = open ? "" : rest.slice(end + TOOL_CLOSE.length)
  }
  if (!found) return { text, replies: [], broken: 0 }
  // a stray closing tag is not shown either
  return { text: (clean + rest).split(TOOL_CLOSE).join("").trim(), replies, broken }
}

// Handles a model that answers with a bare JSON object instead of the marker.
export function extractBareToolCall(text, allowed) {
  if (!allowed?.size) return { text, replies: [] }
  let trimmed = text.trim()
  if (trimmed.startsWith("```")) {
    const nl = trimmed.indexOf("\n")
    if (nl >= 0) {
      trimmed = trimmed.slice(nl + 1).trim()
      if (trimmed.endsWith("```")) trimmed = trimmed.slice(0, -3).trim()
    }
  }
  if (!trimmed.startsWith("{") && !trimmed.startsWith("[")) return { text, replies: [] }
  const replies = repliesFrom(parseEnvelopes(trimmed), allowed)
  return replies.length ? { text: "", replies } : { text, replies: [] }
}

// Throws ToolCallError when the text holds markers and no call could be
// read from any of them.
export function parseClientToolCalls(text, allowed) {
  const marked = extractToolCalls(text, allowed)
  if (marked.broken && !marked.replies.length) throw new ToolCallError(`the model wrote a tool call that could not be read: ${snippet(text)}`)
  return marked.replies.length ? marked : extractBareToolCall(text, allowed)
}

function snippet(text) {
  const at = text.indexOf(TOOL_OPEN)
  const s = (at >= 0 ? text.slice(at) : text).replace(/\s+/g, " ")
  return s.length > 200 ? s.slice(0, 200) + "…" : s
}

// Streams assistant text while a tool-bridge turn is still running. Text is
// passed on as it arrives, except what may still turn out to be a tool call:
// everything from a marker on, and a reply that opens like bare JSON.
export class BridgeStream {
  constructor(allowed, onText) {
    this.allowed = allowed
    this.onText = onText
    this.mode = "start" // start | text | held
    this.pending = ""
    this.emitted = false
  }

  emit(text) {
    if (!text) return
    // leading whitespace waits for real text, so a reply that is only a
    // marker sends no content
    if (!this.emitted && !text.trim()) {
      this.pending = text + this.pending
      return
    }
    this.emitted = true
    this.onText(text)
  }

  push(delta) {
    if (!delta) return
    this.pending += delta
    if (this.mode === "held") return
    if (this.mode === "start") {
      const lead = this.pending.trimStart()
      if (!lead) return
      if (lead[0] === "{" || lead[0] === "[" || lead[0] === "`") {
        this.mode = "held"
        return
      }
      this.mode = "text"
    }
    const at = this.pending.indexOf(TOOL_OPEN)
    if (at >= 0) {
      const before = this.pending.slice(0, at)
      this.pending = this.pending.slice(at)
      this.mode = "held"
      this.emit(before)
      return
    }
    let keep = 0
    for (let n = Math.min(TOOL_OPEN.length - 1, this.pending.length); n > 0; n--) {
      if (TOOL_OPEN.startsWith(this.pending.slice(-n))) {
        keep = n
        break
      }
    }
    const ready = this.pending.slice(0, this.pending.length - keep)
    this.pending = this.pending.slice(this.pending.length - keep)
    this.emit(ready)
  }

  // Ends the turn: sends what is left and returns the tool calls found.
  finish() {
    const rest = this.pending
    this.pending = ""
    let found
    if (this.emitted) {
      found = extractToolCalls(rest, this.allowed)
      if (found.broken && !found.replies.length) throw new ToolCallError(`the model wrote a tool call that could not be read: ${snippet(rest)}`)
    } else found = parseClientToolCalls(rest, this.allowed)
    const { text, replies } = found
    if (replies.length) {
      if (text.trim()) {
        this.emitted = true
        this.onText(text)
      }
      return replies
    }
    if (rest.trim() || this.emitted) this.emit(rest)
    return []
  }
}
