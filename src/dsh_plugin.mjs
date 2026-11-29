// @agent-office-dsh-plugin — agent-office's cordis plugin for DeepSeek Harness.
// Written by `agent-office connect dsh`; edits are overwritten on reconnect.
// No @deepseek-ai imports: everything arrives through `ctx`, so this single
// file mounts from any absolute path.
//
// What it does, all best-effort:
// - The hook socket, through `agent-office hook --source dsh`: the payloads
//   pixtuoid-core's dsh decoder reads (ids, cwd, tool names, approvals), which
//   move the figures. Never prompts or tool arguments.
// - A local task log per session under TRANSCRIPTS, in the subset of Claude
//   Code's transcript shape the office's task reader parses, so one reader
//   serves both CLIs. It holds the human's prompts, the agent's replies and
//   each tool's target fields (path, command, pattern, url, todos), plus how
//   each turn ended, never file contents or tool output; the office sends it
//   to the summary API only when one is configured.
// - A file per host under VIEWING: the ids of the sessions a dsh client shows
//   now, so the office can tell a reply you watched land from one unread.
//   Per host, since the app and a CLI can share one DSH_HOME.
// - A local file bridge under DISPATCH: agent-office asks this Host to create
//   a Session under an office-* preset, optionally submitting its first task.
// - A second file bridge under CONTROL: say, stop, redirect and state for a
//   Session that exists. Its own directory, because a plugin from before it
//   claims and fails every request it finds under DISPATCH.
// - A local HTTP route the page holds open for the Session a click in
//   agent-office picked (JUMP): DSH has no deep link to one, and only the page
//   can switch its main view. The page holds the request instead of polling,
//   because a background tab's timers are clamped and would miss the click.
//   The request names this Host's pid and start marker, since a desktop app
//   and a `dsh web` can share one DSH_HOME.
const HOOK_EXE = __HOOK_EXE__
const TRANSCRIPTS = __TRANSCRIPTS__
const VIEWING = __VIEWING__
const DISPATCH = __DISPATCH__
const CONTROL = __CONTROL__
const JUMP = __JUMP__

import { execFileSync, spawn } from "node:child_process"
import {
  appendFileSync,
  chmodSync,
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  renameSync,
  rmSync,
  watch,
  writeFileSync,
} from "node:fs"
import { join } from "node:path"

// `startMarker` in a viewing file is the host incarnation's macOS
// `pbi_start_tvsec`: the office compares it with pid_start_marker(pid), not
// with the clock. `ps lstart` reports that same epoch second. Resolve it once
// at plugin startup; without a reliable kernel-equivalent value, write no
// viewing file rather than guessing from Date.now().
const START_MARKER = (() => {
  if (process.platform !== "darwin") return undefined
  try {
    const started = execFileSync("ps", ["-p", String(process.pid), "-o", "lstart="], {
      encoding: "utf8",
      env: { ...process.env, LC_ALL: "C" },
      stdio: ["ignore", "pipe", "ignore"],
    }).trim()
    const milliseconds = Date.parse(started)
    const marker = Math.floor(milliseconds / 1000)
    return Number.isSafeInteger(marker) && marker >= 0 ? marker : undefined
  } catch {
    return undefined
  }
})()

// Who holds a claim. The office reads it to tell a Host that died from one
// still working; the marker keeps a reused pid from passing for that Host.
const CLAIM_OWNER = JSON.stringify({ pid: process.pid, startMarker: START_MARKER }) + "\n"

// How long one page request stays open waiting for a click. Long enough that
// a tab left in the background is already waiting when the click happens;
// short enough that a dropped page connects again.
const JUMP_HOLD_MS = 25_000
// How often a held request looks for the click. The office waits about a
// second and a half for the file to disappear, so this stays inside that.
const JUMP_TICK_MS = 50

function hold(ms, signal) {
  return new Promise((resolve) => {
    if (signal?.aborted) {
      resolve()
      return
    }
    let timer
    const finish = () => {
      clearTimeout(timer)
      signal?.removeEventListener("abort", finish)
      resolve()
    }
    timer = setTimeout(finish, ms)
    signal?.addEventListener("abort", finish, { once: true })
  })
}

function jumpResponse(jump) {
  return new Response(JSON.stringify(jump ?? {}), {
    status: 200,
    headers: {
      "content-type": "application/json; charset=utf-8",
      "cache-control": "no-store",
    },
  })
}

// How long a Host that has not loaded a Session leaves its request to one
// that has.
const CONTROL_YIELD_MS = 1500
// The office stops waiting 30 seconds after a claim. Nothing new may start
// this long after it, or a message could arrive once its sender was told the
// outcome is unknown.
const CONTROL_RUN_MS = 25_000
const CONTROL_SETTLE_MS = 15_000
const CONTROL_ACTIVITY_MS = 2000

// Under the request ids of both bridges: what the office put in a queue, and
// so may take out again.
const OFFICE_REQUEST = "agent-office-"

// The longest reply kept, in UTF-8 bytes. The end stays, because a question
// for the reader is the last paragraph.
const REPLY_BYTES = 64 * 1024
const REPLY_CUT = "…\n"

function replyText(data) {
  // DSH wraps the message; before 0.2 its content sat on the event itself.
  const content = Array.isArray(data?.message?.content) ? data.message.content : data?.content
  if (!Array.isArray(content)) return ""
  const text = content
    .filter((b) => b?.type === "text" && typeof b.text === "string")
    .map((b) => b.text)
    .join("\n\n")
  const bytes = Buffer.from(text)
  if (bytes.length <= REPLY_BYTES) return text
  let start = bytes.length - REPLY_BYTES + Buffer.byteLength(REPLY_CUT)
  while ((bytes[start] & 0xc0) === 0x80) start++
  return REPLY_CUT + bytes.toString("utf8", start)
}

// DSH's plugins can add endings, and it ends a turn its Host died in as
// `interrupted`. None of those may read as success.
const TURN_ENDS = new Set(["completed", "aborted", "error", "blocked", "max-tokens"])

function writeResult(dir, name, result) {
  const file = join(dir, `${name}.result.json`)
  const tmp = `${file}.${process.pid}.tmp`
  try {
    rmSync(tmp, { force: true })
    writeFileSync(tmp, JSON.stringify(result) + "\n", { mode: 0o600, flag: "wx" })
    renameSync(tmp, file)
    return true
  } catch {
    try {
      rmSync(tmp, { force: true })
    } catch {}
    return false
  }
}

// Polls as well as watches: watchers can miss a rename, and requests written
// while this Host was down are picked up on startup.
function pollDir(dir, scan) {
  let watcher
  try {
    mkdirSync(dir, { recursive: true, mode: 0o700 })
    chmodSync(dir, 0o700)
    watcher = watch(dir, scan)
    watcher.on("error", () => {})
    scan()
  } catch {}
  const timer = setInterval(scan, 250)
  timer.unref?.()
  return () => {
    clearInterval(timer)
    try {
      watcher?.close()
    } catch {}
  }
}

function isRequest(name) {
  return name.endsWith(".json") && !name.endsWith(".result.json") && !name.endsWith(".claim.json")
}

// Why a control request was not carried out, under the office's own codes.
class Refusal extends Error {
  constructor(code, message) {
    super(message)
    this.code = code
  }
}

function messageOf(error) {
  try {
    return String(error instanceof Error ? error.message : error)
  } catch {
    return "unknown error"
  }
}

export const name = "agent-office"
export const inject = ["agents"]

// The tool input fields the task reader shows or classifies by. Everything
// else (file contents, edit strings, subagent prompts) stays out of the log.
const KEEP_ARGS = ["file_path", "path", "command", "description", "pattern", "query", "url", "todos"]

// Every listener is synchronous, returns nothing and never throws, so this
// plugin cannot stall a tool call, a prompt, or shutdown.
export function apply(ctx) {
  // One shim at a time, in emit order: an approval decision that lands before
  // its ask would strand the figure waiting.
  let queue = Promise.resolve()
  const send = (payload) => {
    try {
      payload._pid = typeof process !== "undefined" ? process.pid : undefined
      const line = JSON.stringify(payload) + "\n"
      queue = queue.then(
        () =>
          new Promise((settled) => {
            try {
              const proc = spawn(HOOK_EXE, ["hook", "--source", "dsh"], {
                stdio: ["pipe", "ignore", "ignore"],
              })
              proc.on("error", settled)
              proc.on("close", settled)
              proc.stdin.on("error", () => {})
              proc.stdin.end(line)
            } catch {
              settled()
            }
          }),
      )
    } catch {}
  }

  // Sync appends keep lines in emit order; each is a few hundred bytes.
  let dirReady = false
  const log = (sessionId, record) => {
    try {
      if (!dirReady) {
        mkdirSync(TRANSCRIPTS, { recursive: true, mode: 0o700 })
        dirReady = true
      }
      const file = join(TRANSCRIPTS, sessionId.replace(/[^A-Za-z0-9._-]/gu, "_") + ".jsonl")
      appendFileSync(file, JSON.stringify(record) + "\n", { mode: 0o600 })
    } catch {}
  }

  // Only `origin: "subagent"` marks real delegation; a user branch stamps
  // `parentSession` too and must not render as a child.
  const base = (header) => ({
    sessionId: String(header.id),
    ...(header.cwd ? { cwd: header.cwd } : {}),
    ...(header.agentPreset ? { agentPreset: String(header.agentPreset) } : {}),
    ...(header.origin === "subagent" && header.parentSession
      ? { parentSession: String(header.parentSession) }
      : {}),
  })

  const started = new Set()
  const sendStart = (agent) => {
    try {
      const header = agent.session.header
      if (started.has(String(header.id))) return
      started.add(String(header.id))
      send({ type: "session_start", ...base(header) })
      if (header.agentPreset) {
        log(String(header.id), { type: "agent-office", agentPreset: String(header.agentPreset) })
      }
    } catch {}
  }
  const sendEnd = (agent) => {
    try {
      const header = agent.session.header
      if (!started.delete(String(header.id))) return
      send({ type: "session_end", ...base(header) })
    } catch {}
  }

  // `agent/created` is serial: dsh holds creation until it returns, and a
  // throw fails the agent's creation, so sendStart reads it inside its try.
  ctx.on("agent/created", (payload) => sendStart(payload?.agent))
  ctx.on("agent/disposed", ({ agent }) => sendEnd(agent))

  const slim = (raw) => {
    let args = raw
    if (typeof raw === "string") {
      try {
        args = JSON.parse(raw)
      } catch {
        return {}
      }
    }
    const out = {}
    if (!args || typeof args !== "object") return out
    for (const k of KEEP_ARGS) {
      if (k === "todos" && Array.isArray(args.todos)) {
        out.todos = args.todos.map((t) => ({ content: String(t?.content ?? ""), status: t?.status }))
      } else if (typeof args[k] === "string") {
        out[k] = args[k].slice(0, 300)
      }
    }
    return out
  }

  // approval/decided carries only {id, outcome}; the asked side owns
  // callId/toolName, so remember the pair until it resolves.
  const asked = new Map()
  // Calls the user turned down: their error result is not the agent failing.
  const rejected = new Set()
  ctx.on("session/event", (session, event) => {
    try {
      const header = session.header
      const sid = String(header.id)
      const d = event.data
      switch (event.type) {
        case "user/message":
          // Only the human's words: injected context (instructions, runtime
          // and time snapshots, skill catalogs) has its own source kind.
          if (d?.source?.kind === "user" && Array.isArray(d.content)) {
            const text = d.content
              .filter((b) => b?.type === "text" && typeof b.text === "string")
              .map((b) => b.text)
              .join(" ")
            if (text.trim())
              log(sid, {
                type: "user",
                // When the turn began, for the card's turn clock.
                timestamp: new Date().toISOString(),
                message: { content: text.slice(0, 4000) },
              })
          }
          break
        case "tool/call":
          send({
            type: "tool_call",
            ...base(header),
            ...(d.callId ? { callId: String(d.callId) } : {}),
            toolName: d.name,
          })
          log(sid, {
            type: "assistant",
            message: {
              content: [
                {
                  type: "tool_use",
                  ...(d.callId ? { id: String(d.callId) } : {}),
                  name: String(d.name ?? "?"),
                  input: slim(d.arguments),
                },
              ],
            },
          })
          break
        case "tool/result": {
          const callId = d.message?.toolCallId ? String(d.message.toolCallId) : undefined
          send({ type: "tool_result", ...base(header), ...(callId ? { callId } : {}) })
          const wasRejected = callId !== undefined && rejected.delete(callId)
          log(sid, {
            type: "user",
            message: {
              content: [
                {
                  type: "tool_result",
                  ...(callId ? { tool_use_id: callId } : {}),
                  is_error: d.message?.isError === true,
                  ...(wasRejected ? { rejected: true } : {}),
                },
              ],
            },
          })
          break
        }
        case "approval/asked":
          asked.set(String(d.id), { callId: d.callId, toolName: d.toolName })
          send({
            type: "approval_asked",
            ...base(header),
            ...(d.callId ? { callId: String(d.callId) } : {}),
            toolName: d.toolName,
            ...(d.reason ? { reason: d.reason } : {}),
          })
          break
        case "approval/decided": {
          const pair = asked.get(String(d.id))
          asked.delete(String(d.id))
          if (pair?.callId && d.outcome !== "allowed-once") rejected.add(String(pair.callId))
          send({
            type: "approval_decided",
            ...base(header),
            outcome: d.outcome,
            ...(pair?.callId ? { callId: String(pair.callId) } : {}),
            ...(pair?.toolName ? { toolName: pair.toolName } : {}),
          })
          break
        }
        case "assistant/message":
          // The reply's text, which the office reads a finished turn's outcome from.
          {
            const text = replyText(d)
            if (text.trim())
              log(sid, {
                type: "assistant",
                timestamp: new Date().toISOString(),
                message: { content: [{ type: "text", text }] },
              })
          }
          break
        case "turn/start":
          // Opens the turn: the figure keeps its desk between calls.
          send({ type: "turn_start", ...base(header) })
          break
        case "turn/end":
          send({ type: "turn_end", ...base(header) })
          {
            const kind = d?.reason?.kind ?? d?.reason
            const reason = TURN_ENDS.has(kind) ? kind : "error"
            // A Host shutting down aborts its turns too; only the cause tells
            // that apart from someone stopping this one.
            const cause = reason === "aborted" ? d.reason?.reason?.kind : undefined
            log(sid, {
              type: "agent-office",
              event: "turn_end",
              reason,
              ...(typeof cause === "string" ? { cause } : {}),
              timestamp: new Date().toISOString(),
            })
          }
          break
        default:
      }
    } catch {}
  })

  // A dsh client follows (`session/follow`) the one session in its main
  // view, and only that one: switching opens the new stream and closes the
  // old. No event says so, so the controller's follow is wrapped to count
  // the open streams per session. Not a listener: it yields what follow
  // yields, untouched, and the counting never throws into it. A dsh without
  // the controller, or with follow shaped otherwise, is left as it was.
  ctx.inject(["sessionController"], (ctx) => {
    const controller = ctx.sessionController
    const follow = controller?.follow
    const open = new Map()
    // Streams it wrapped can outlive it (a reload swaps the plugin under open
    // streams); their ends must not rewrite the file the new one keeps.
    let disposed = false
    // Named by pid, whose startMarker the office also checks: a crash skips
    // the cleanup below, and pid reuse must not resurrect the old host's views.
    const file = join(VIEWING, `${process.pid}.json`)
    const write = () => {
      if (disposed || START_MARKER === undefined) return
      try {
        mkdirSync(VIEWING, { recursive: true, mode: 0o700 })
        const tmp = file + ".tmp"
        writeFileSync(
          tmp,
          JSON.stringify({ pid: process.pid, startMarker: START_MARKER, sessions: [...open.keys()] }),
          { mode: 0o600 },
        )
        renameSync(tmp, file)
      } catch {}
    }
    const track = (id, delta) => {
      const n = (open.get(id) ?? 0) + delta
      if (n > 0) open.set(id, n)
      else open.delete(id)
      write()
    }
    let wrapped
    ctx.effect(() => () => {
      disposed = true
      // Another plugin may have wrapped ours since: theirs stays.
      if (wrapped !== undefined && controller?.follow === wrapped) controller.follow = follow
      try {
        rmSync(file, { force: true })
      } catch {}
    })
    if (typeof follow !== "function") {
      write()
      return
    }
    wrapped = async function* (request, signal) {
      let id
      try {
        const address = request?.address
        const raw = address?.kind === "subagent" ? undefined : address?.childSessionId ?? address?.sessionId
        if (raw != null) {
          id = String(raw)
          track(id, 1)
        }
      } catch {}
      try {
        yield* follow.call(this, request, signal)
      } finally {
        if (id !== undefined) track(id, -1)
      }
    }
    controller.follow = wrapped
    write()
  })

  // A click in agent-office names a Session it wants in view. DSH has no
  // deep link to one, so the office leaves the id here and the page holds a
  // request open until this Host has one. A timer in the page would be
  // clamped while the tab is in the background, and the click would expire
  // first. Only the Host the request names may take it, and taking it removes
  // it: one click opens one page, once. A request for another Host is left
  // alone; an expired one is dropped by whichever Host reads it.
  ctx.inject(["connection"], (ctx) => {
    const take = () => {
      let text
      try {
        text = readFileSync(JUMP, "utf8")
      } catch {
        return undefined
      }
      const remove = () => {
        try {
          rmSync(JUMP, { force: true })
        } catch {}
      }
      let request
      try {
        request = JSON.parse(text)
      } catch {
        remove()
        return undefined
      }
      const mine =
        START_MARKER !== undefined
        && request?.pid === process.pid
        && request?.startMarker === START_MARKER
      const fresh = typeof request?.expiresAt === "number" && Date.now() < request.expiresAt
      const sessionId = typeof request?.sessionId === "string" ? request.sessionId : ""
      if (mine || !fresh) remove()
      return mine && fresh && sessionId ? { sessionId } : undefined
    }
    ctx.effect(
      () =>
        ctx.connection.fetch.register({
          path: "/api/agent-office/jump",
          methods: ["GET"],
          requestBody: "buffered",
          fetch: async (request) => {
            const signal = request?.signal
            const deadline = Date.now() + JUMP_HOLD_MS
            try {
              while (!signal?.aborted && Date.now() < deadline) {
                const jump = take()
                if (jump) return jumpResponse(jump)
                await hold(JUMP_TICK_MS, signal)
              }
            } catch {}
            return jumpResponse(undefined)
          },
        }),
      "agent-office: jump route",
    )
  })

  // The dispatch bridge. Requests run one at a time so a create and its
  // optional first prompt stay in order. Every failure is a result file, never an escaped rejection.
  ctx.inject(["sessionController"], (ctx) => {
    const roles = new Set([
      "product",
      "ux",
      "architect",
      "frontend",
      "backend",
      "qa",
      "devops",
      "reviewer",
      "pm",
    ])
    const queued = new Set()
    let dispatchQueue = Promise.resolve()
    let closed = false

    // Only a result safely written to disk releases the claim. A failed write
    // leaves it in place: another Host must not execute the request again.
    const finish = (id, claim, result) => {
      if (!writeResult(DISPATCH, id, { id, ...result })) return
      try {
        rmSync(claim, { force: true })
      } catch {}
    }

    const dispatch = async (name, claim) => {
      const id = name.slice(0, -".json".length)
      const path = join(DISPATCH, name)
      let createdIdentity
      try {
        if (!/^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/.test(id) || id.endsWith(".result")) {
          throw new Error("invalid dispatch id")
        }
        const request = JSON.parse(readFileSync(path, "utf8"))
        if (!request || typeof request !== "object" || Array.isArray(request)) {
          throw new Error("dispatch request must be an object")
        }
        if (request.id !== id) throw new Error("dispatch id does not match its file name")
        if (!roles.has(request.role)) throw new Error("unknown dispatch role")
        if (typeof request.cwd !== "string" || !request.cwd.trim()) {
          throw new Error("dispatch cwd must be a non-empty string")
        }
        if (typeof request.prompt !== "string") throw new Error("dispatch prompt must be a string")
        if (typeof request.submit !== "boolean") throw new Error("dispatch submit must be a boolean")
        if (!Number.isFinite(request.expiresAt) || !Number.isSafeInteger(request.expiresAt)) {
          throw new Error("dispatch expiresAt must be a finite safe integer")
        }
        const ensureActive = () => {
          if (Date.now() >= request.expiresAt) throw new Error("dispatch request expired")
          if (!existsSync(path)) throw new Error("dispatch request was cancelled")
        }

        const agentPreset = `office-${request.role}`
        ensureActive()
        // A Session joins a sidebar Workspace only when created by its id; by
        // cwd alone it belongs to none, and is lost once you look away. The
        // registry reuses the directory's Workspace or registers one, as Add
        // workspace does. A Host without it still gets the Session by cwd.
        const registry = ctx.get("workspaceRegistry")
        const workspace = registry ? await registry.create(request.cwd) : undefined
        ensureActive()
        const created = await ctx.sessionController.create(
          workspace ? { workspaceId: workspace.id, agentPreset } : { cwd: request.cwd, agentPreset },
        ).catch((error) => {
          // A Session made but not attached to its Workspace still exists:
          // report it, or the user retries into a duplicate.
          const made = error?.details?.sessionId
          if (typeof made === "string" && made) createdIdentity = { sessionId: made, agentPreset }
          throw error
        })
        if (typeof created?.sessionId !== "string" || !created.sessionId) {
          throw new Error("DSH did not return a session id")
        }
        createdIdentity = {
          sessionId: created.sessionId,
          agentPreset: created.agentPreset ?? agentPreset,
        }
        if (request.submit) {
          // create has committed, but prompt must not follow an expired or
          // cancelled request. The error result keeps the created identity.
          ensureActive()
          await ctx.sessionController.prompt(
            {
              requestId: `agent-office-${id}`,
              sessionId: created.sessionId,
              mode: "queue",
              content: [{ type: "text", text: request.prompt }],
            },
            new AbortController().signal,
          )
        }
        finish(id, claim, { ok: true, ...createdIdentity })
      } catch (error) {
        finish(id, claim, { ok: false, error: messageOf(error).slice(0, 2000), ...createdIdentity })
      }
    }

    const scan = () => {
      if (closed) return
      try {
        for (const name of readdirSync(DISPATCH).sort()) {
          if (!isRequest(name) || queued.has(name)) continue
          const id = name.slice(0, -".json".length)
          if (existsSync(join(DISPATCH, `${id}.result.json`))) continue
          // A pre-existing claim is never taken over, even if its owner died.
          // Request ids are fresh, so an old claim must not start a duplicate.
          queued.add(name)
          const claim = join(DISPATCH, `${id}.claim.json`)
          try {
            writeFileSync(claim, CLAIM_OWNER, { mode: 0o600, flag: "wx" })
          } catch {
            continue
          }
          dispatchQueue = dispatchQueue.then(() => dispatch(name, claim)).catch(() => {})
        }
      } catch {}
    }

    const stop = pollDir(DISPATCH, scan)
    ctx.effect(() => () => {
      closed = true
      stop()
    })
  })

  // The control bridge. Unlike a dispatch, a claim and its result stay after
  // the request is gone: the same operation asked for again gets that answer
  // and never runs twice. Nor is a claim ever taken over.
  ctx.inject(["sessionController"], (scope) => {
    const controller = scope.sessionController
    // One operation at a time on each Session; others do not wait for it.
    const chains = new Map()
    const firstSeen = new Map()
    let closed = false

    const loaded = (sessionId) => ctx.agents.get(sessionId)
    // What would still run once the Session goes on. DSH's own context
    // messages only ride along with a turn someone else starts.
    const waiting = (queue) => queue.filter((item) => item.placement !== "context")
    const ours = (item) => typeof item.rpcId === "string" && item.rpcId.startsWith(OFFICE_REQUEST)
    const signal = () => new AbortController().signal

    // Background work, by kind and count: a job's label is its command line,
    // which can hold a secret. Null is not knowing, never none. A Host that
    // has not loaded the Session cannot see what another one runs for it.
    const activityOf = async (sessionId) => {
      let timer
      try {
        const event = "workspace/session-activity"
        if (loaded(sessionId) === undefined) return null
        // With nobody listening, asking would answer "none" as well.
        if (scope.events.dispatch("waterfall", [event]).length === 0) return null
        const found = await Promise.race([
          scope.waterfall(event, { sessionId }, () => Promise.resolve([])),
          new Promise((resolve) => {
            timer = setTimeout(resolve, CONTROL_ACTIVITY_MS)
          }),
        ])
        if (!Array.isArray(found)) return null
        // `turn` is what `running` says already.
        return found
          .filter((entry) => entry.kind !== "turn")
          .map((entry) => ({
            kind: String(entry.kind),
            count: Array.isArray(entry.items) ? entry.items.length : null,
          }))
      } catch {
        return null
      } finally {
        clearTimeout(timer)
      }
    }
    // A schedule is not running: it only starts a turn some time later.
    const working = (activity) => activity === null || activity.some(({ kind }) => kind !== "schedule")

    const control = async (stem, claimedAt) => {
      const path = join(CONTROL, `${stem}.json`)
      const unknown = {
        cursor: null,
        running: null,
        active: null,
        pendingInput: [],
        queueRemaining: null,
        activity: null,
      }
      const result = { accepted: false, queueRemoved: 0, interrupted: null, ...unknown }
      let request
      let refusal
      // Whether the Session may have been changed. Until then, every failure
      // proves that nothing was done.
      let acted = false
      try {
        request = JSON.parse(readFileSync(path, "utf8"))
        const { id, op, sessionId, text, expiresAt } = request ?? {}
        if (
          request?.v !== 1
          || typeof id !== "string"
          || (op === "state" ? !stem.startsWith(`${id}.state.`) : stem !== `${id}.${op}`)
          || !["state", "say", "stop", "redirect"].includes(op)
          || typeof sessionId !== "string"
          || !sessionId
          || !Number.isSafeInteger(expiresAt)
          || ((op === "say" || op === "redirect") && !(typeof text === "string" && text.trim()))
        ) {
          throw new Refusal("bad_request", "invalid control request")
        }
        if (
          !["state", "prompt", "cancel", "updateQueue", "wait"].every(
            (method) => typeof controller?.[method] === "function",
          )
        ) {
          throw new Refusal("unsupported", "this DSH version cannot be controlled; nothing was done")
        }

        // Both are checked again right before the first change. A request
        // file that is gone means its sender gave up.
        const gone = () => closed || !existsSync(path)
        const ensureActive = () => {
          if (Date.now() >= expiresAt) throw new Refusal("host_down", "the request expired; nothing was done")
          if (gone()) throw new Refusal("host_down", "the request was cancelled; nothing was done")
        }

        const look = async () => {
          Object.assign(result, unknown)
          const state = await controller.state({ sessionId }, signal())
          // For a Session it has not loaded, DSH says `running: false`. That
          // is only this Host: another one may be running it.
          Object.assign(result, {
            cursor: Number.isSafeInteger(state.cursor) && state.cursor >= 0 ? state.cursor : null,
            active: state.active,
            running: state.active ? state.running : null,
            pendingInput: state.pendingInput,
            queueRemaining: Array.isArray(state.queue) ? waiting(state.queue).length : null,
          })
          return state
        }

        // Loading takes the Session's write lock, the only proof that no
        // other Host runs it. DSH has no call for that alone; removing an item
        // no queue holds loads the Session and changes nothing.
        const load = async () => {
          if ((await look()).active) return
          ensureActive()
          try {
            await controller.updateQueue({
              sessionId,
              itemId: `${OFFICE_REQUEST}none`,
              action: { kind: "remove" },
            })
          } catch (error) {
            if (error?.code === "session/writer-held") {
              throw new Refusal(
                "locked",
                "another DSH Host has this session open and did not take the request; if it runs an old plugin, run agent-office connect dsh and restart it. Nothing was done",
              )
            }
            if (error?.code !== "session/queue-item-not-found") {
              throw new Refusal("wake_failed", `DSH could not load the session, nothing was done: ${messageOf(error)}`)
            }
          }
          if (!(await look()).active) {
            throw new Refusal("wake_failed", "DSH did not load the session; nothing was done")
          }
        }

        // DSH accepts a message for an archived Session and never runs it.
        const ensureNotArchived = (done) => {
          const archived = scope.get("workspaceRegistry")?.archivedSessionIds
          if (!Array.isArray(archived)) {
            throw new Refusal("unsupported", `cannot tell whether the session is archived in DSH; ${done}`)
          }
          if (archived.includes(sessionId)) {
            throw new Refusal("host_archived", `the session is archived in DSH: restore it there first; ${done}`)
          }
        }

        // Anything still queued would run before the new message.
        const ensureIdle = (state, busy, done) => {
          if (state.pendingInput.length > 0) {
            throw new Refusal("waiting", `the session is waiting for an answer in DSH; ${done}`)
          }
          if (!state.active || state.running) {
            throw new Refusal(busy, `the session is running; ${done}`)
          }
          if (waiting(state.queue).length > 0) {
            throw new Refusal("queue_pending", `the session has queued messages; ${done}`)
          }
        }

        // From here on, every failure is unknown: an error can come after DSH
        // queued the message, and the office resends on any other code.
        const prompt = async () => {
          acted = true
          const answer = await controller.prompt(
            {
              requestId: OFFICE_REQUEST + id,
              sessionId,
              mode: "queue",
              content: [{ type: "text", text }],
            },
            signal(),
          )
          if (answer?.accepted !== true) throw new Error("DSH did not say it accepted the message")
          result.accepted = true
        }

        const say = async () => {
          const done = "nothing was sent"
          ensureNotArchived(done)
          await load()
          const activity = await activityOf(sessionId)
          const state = await look()
          result.activity = activity
          ensureIdle(state, "busy", done)
          if (working(activity)) {
            throw new Refusal(
              "background",
              activity === null
                ? `DSH cannot say whether background work is running; ${done}`
                : `background work is still running; ${done}`,
            )
          }
          ensureNotArchived(done)
          ensureActive()
          await prompt()
        }

        const ensureNoUserQueue = (state) => {
          const theirs = waiting(state.queue ?? []).filter((item) => !ours(item)).length
          if (theirs > 0) {
            throw new Refusal(
              "queue_pending",
              `${theirs} queued message(s) are not the office's: handle them in DSH first; the turn was not stopped`,
            )
          }
        }

        const stop = async () => {
          await load()
          const before = await look()
          ensureNoUserQueue(before)
          ensureActive()
          // Cancelling keeps the queue, and the next message would run it.
          for (const item of waiting(before.queue ?? []).filter(ours)) {
            acted = true
            try {
              await controller.updateQueue({ sessionId, itemId: item.id, action: { kind: "remove" } })
              result.queueRemoved++
            } catch (error) {
              // Its turn has started: cancelling stops it.
              if (error?.code !== "session/queue-item-not-found") throw error
            }
          }
          ensureNoUserQueue(await look())

          const ends = []
          const unwatch = scope.on("session/event", (session, event) => {
            if (event.type === "turn/end" && String(session.header.id) === sessionId) {
              ends.push(event.data?.reason?.kind)
            }
          })
          const until = Math.min(Date.now() + CONTROL_SETTLE_MS, claimedAt + CONTROL_RUN_MS)
          let settled = false
          const wasRunning = loaded(sessionId)?.status === "running"
          try {
            acted = true
            await controller.cancel({ sessionId })
            // What it was asking for is withdrawn only as the turn unwinds, so
            // `input-required` is not an end yet.
            for (let left; !settled && (left = until - Date.now()) > 0; ) {
              const { reason } = await controller
                .wait({ sessionId, timeoutMs: left, maxMessages: 1 }, signal())
                .catch((error) => {
                  if (error?.code === "session/wait-timeout") return { reason: "timeout" }
                  throw error
                })
              settled = reason === "idle"
              if (!settled) await hold(Math.min(50, Math.max(0, until - Date.now())))
            }
          } finally {
            unwatch()
            // A turn that was already ending can complete before the cancel
            // reaches it, and then nothing was cut off.
            result.interrupted = !wasRunning
              ? false
              : ends.length > 0
                ? ends[0] === "aborted"
                : settled || null
          }
          const after = await look()
          if (!settled || !after.active || after.running !== false) {
            throw new Refusal("stop_timeout", "the session was asked to stop, but DSH did not confirm that it has")
          }
          if (after.queue === null || waiting(after.queue).length > 0) {
            throw new Refusal("queue_pending", "the turn has stopped, but new messages are queued")
          }
          result.activity = await activityOf(sessionId)
        }

        const redirect = async () => {
          ensureNotArchived("nothing was done")
          await stop()
          const done = "the session was stopped, and the new message was not sent"
          // A cancelled turn's own children can take a moment to end.
          const until = Math.min(Date.now() + CONTROL_ACTIVITY_MS, claimedAt + CONTROL_RUN_MS)
          while (result.activity !== null && working(result.activity) && Date.now() < until) {
            await hold(100)
            result.activity = await activityOf(sessionId)
          }
          const { activity } = result
          const state = await look()
          result.activity = activity
          ensureIdle(state, "raced", done)
          if (working(activity)) {
            throw new Refusal(
              "leftover",
              activity === null
                ? `DSH cannot say whether background work is running; ${done}`
                : `background work is still running; ${done}`,
            )
          }
          ensureNotArchived(done)
          if (gone() || Date.now() >= claimedAt + CONTROL_RUN_MS) {
            throw new Refusal("wake_failed", `the request ran out of time; ${done}`)
          }
          await prompt()
        }

        ensureActive()
        if (op === "state") {
          await look()
          result.activity = await activityOf(sessionId)
        } else {
          await { say, stop, redirect }[op]()
        }
        // Accepted stays accepted whatever this read finds.
        if (result.accepted) {
          const { activity } = result
          await look().catch(() => {})
          result.activity = activity
        }
      } catch (error) {
        refusal =
          error instanceof Refusal
            ? error
            : acted
              ? new Refusal("unknown", `the outcome is unknown: ${messageOf(error)}`)
              : error?.code === "session/not-found"
                ? new Refusal("no_such_task", "DSH has no such session; nothing was done")
                : error?.code === "ENOENT"
                  ? new Refusal("host_down", "the request was cancelled; nothing was done")
                  : new Refusal("host_down", `DSH failed before anything was done: ${messageOf(error)}`)
      }
      writeResult(CONTROL, stem, {
        id: typeof request?.id === "string" ? request.id : stem,
        op: request?.op,
        sessionId: typeof request?.sessionId === "string" ? request.sessionId : "",
        ok: refusal === undefined,
        ...result,
        code: refusal?.code ?? null,
        error: refusal?.message.slice(0, 2000) ?? null,
      })
      // It holds the message, and the claim already keeps it from running
      // again even when the result could not be written.
      try {
        rmSync(path, { force: true })
      } catch {}
    }

    const scan = () => {
      if (closed) return
      try {
        const names = readdirSync(CONTROL).filter(isRequest)
        for (const stem of firstSeen.keys()) {
          if (!names.includes(`${stem}.json`)) firstSeen.delete(stem)
        }
        for (const name of names.sort()) {
          const stem = name.slice(0, -".json".length)
          const claim = join(CONTROL, `${stem}.claim.json`)
          if (existsSync(claim) || existsSync(join(CONTROL, `${stem}.result.json`))) continue
          if (!firstSeen.has(stem)) firstSeen.set(stem, Date.now())
          let request
          try {
            request = JSON.parse(readFileSync(join(CONTROL, name), "utf8"))
          } catch (error) {
            if (error?.code === "ENOENT") continue
          }
          const sessionId = String(request?.sessionId ?? "")
          if (
            loaded(sessionId) === undefined
            && Date.now() - firstSeen.get(stem) < CONTROL_YIELD_MS
          ) continue
          try {
            writeFileSync(claim, CLAIM_OWNER, { mode: 0o600, flag: "wx" })
          } catch {
            continue
          }
          const claimedAt = Date.now()
          const next = (chains.get(sessionId) ?? Promise.resolve())
            .then(() => control(stem, claimedAt))
            .catch(() => {})
            .finally(() => {
              if (chains.get(sessionId) === next) chains.delete(sessionId)
            })
          chains.set(sessionId, next)
        }
      } catch {}
    }

    const stopPolling = pollDir(CONTROL, scan)
    scope.effect(() => () => {
      closed = true
      stopPolling()
    })
  })

  // The plugin's fiber may unwind before the agent registry's, so
  // agent/disposed is not guaranteed for every live agent: sweep them here.
  ctx.effect(() => () => {
    try {
      for (const agent of ctx.agents.list()) sendEnd(agent)
    } catch {}
  })
}
