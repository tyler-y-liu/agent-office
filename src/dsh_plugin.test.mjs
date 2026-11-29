import assert from "node:assert/strict"
import { execFileSync, spawn } from "node:child_process"
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  renameSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import test from "node:test"
import { pathToFileURL } from "node:url"

// The process start marker is deliberately Darwin-only, just like the plugin.
const darwin = { skip: process.platform === "darwin" ? false : "requires the Darwin start marker" }

function writePlugin(dir, control = join(dir, "control")) {
  const source = readFileSync(new URL("./dsh_plugin.mjs", import.meta.url), "utf8")
  const literal = (value) => JSON.stringify(value)
  const pluginPath = join(dir, "plugin.mjs")
  // Long enough for what a test lets end, short for what it never does.
  const settle = "const CONTROL_SETTLE_MS = 15_000"
  assert.ok(source.includes(settle))
  writeFileSync(
    pluginPath,
    source
      .replace(settle, "const CONTROL_SETTLE_MS = 1000")
      .replace("__HOOK_EXE__", literal(join(dir, "agent-office")))
      .replace("__TRANSCRIPTS__", literal(join(dir, "transcripts")))
      .replace("__VIEWING__", literal(join(dir, "viewing")))
      .replace("__DISPATCH__", literal(join(dir, "dispatch")))
      .replace("__CONTROL__", literal(control))
      .replace("__JUMP__", literal(join(dir, "jump.json"))),
  )
  return pluginPath
}

async function loadPlugin(t, follow, shared = {}) {
  const dir = shared.dir ?? mkdtempSync(join(tmpdir(), "agent-office-dsh-plugin-"))
  const viewing = join(dir, "viewing")
  const jump = join(dir, "jump.json")
  const pluginPath = writePlugin(dir)
  const plugin = await import(pathToFileURL(pluginPath).href)
  const controller = shared.controller ?? { follow }
  const disposers = []
  const effect = (register) => {
    const dispose = register()
    if (typeof dispose === "function") disposers.push(dispose)
  }
  const routes = new Map()
  const injected = {
    sessionController: controller,
    connection: {
      fetch: {
        register(route) {
          routes.set(route.path, route)
          return () => routes.delete(route.path)
        },
      },
    },
    effect,
    get() {
      return undefined
    },
  }
  const services = []
  plugin.apply({
    agents: { list: () => [] },
    on() {},
    effect,
    inject(requested, callback) {
      services.push(requested)
      callback(injected)
    },
  })
  const file = join(viewing, `${process.pid}.json`)
  let disposed = false
  const dispose = () => {
    if (disposed) return
    disposed = true
    for (const cleanup of disposers.splice(0).reverse()) cleanup()
  }
  t.after(() => {
    dispose()
    rmSync(dir, { recursive: true, force: true })
  })
  return {
    controller,
    dir,
    jump,
    routes,
    services,
    originalFollow: follow,
    file,
    dispose,
    marker() {
      assert.equal(existsSync(file), true, `viewing marker was not created: ${file}`)
      return JSON.parse(readFileSync(file, "utf8"))
    },
    sessions() {
      return JSON.parse(readFileSync(file, "utf8")).sessions
    },
  }
}

function root(id) {
  return { address: { kind: "session", sessionId: id } }
}

function subagent(id) {
  return {
    address: {
      kind: "subagent",
      parentSessionId: "parent",
      childSessionId: id,
      mode: "continuable",
    },
  }
}

// Without a marker at apply time, desktop rejects the host even before the first view.
test("apply wraps direct follow and immediately writes a valid marker", darwin, async (t) => {
  const original = async function* () {}
  const env = await loadPlugin(t, original)
  assert.notEqual(env.controller.follow, original)
  assert.deepEqual(env.services, [["sessionController"], ["connection"], ["sessionController"], ["sessionController"]], "viewing, jump, dispatch, control")
  const marker = env.marker()
  assert.equal(marker.pid, process.pid)
  assert.deepEqual(marker.sessions, [])
  const started = execFileSync("ps", ["-p", String(process.pid), "-o", "lstart="], {
    encoding: "utf8",
    env: { ...process.env, LC_ALL: "C" },
  }).trim()
  assert.equal(marker.startMarker, Math.floor(Date.parse(started) / 1000))
  assert.equal(statSync(env.file).mode & 0o777, 0o600)
  env.dispose()
  assert.equal(env.controller.follow, original)
  assert.equal(existsSync(env.file), false)
})

// A duplicate stream must not make closing one stream hide another live view.
test("follow preserves receiver and arguments while repeat roots close independently", darwin, async (t) => {
  const calls = []
  const firstFrame = { type: "first" }
  const secondFrame = { type: "second" }
  const original = async function* (request, signal) {
    calls.push({ receiver: this, request, signal })
    yield calls.length === 1 ? firstFrame : secondFrame
  }
  const env = await loadPlugin(t, original)
  env.marker()
  const request = root("root")
  const signal = new AbortController().signal
  const first = env.controller.follow(request, signal)
  const second = env.controller.follow(request, signal)
  assert.deepEqual(await first.next(), { value: firstFrame, done: false })
  assert.deepEqual(env.sessions(), ["root"])
  assert.deepEqual(await second.next(), { value: secondFrame, done: false })
  assert.deepEqual(env.sessions(), ["root"])
  assert.deepEqual(calls, [
    { receiver: env.controller, request, signal },
    { receiver: env.controller, request, signal },
  ])
  await first.return()
  assert.deepEqual(env.sessions(), ["root"])
  await second.return()
  assert.deepEqual(env.sessions(), [])
})

// Following a delegated child is not the same as switching the main root view.
test("subagent follow streams pass through without becoming viewed roots", darwin, async (t) => {
  const frame = { type: "child-frame" }
  const original = async function* () {
    yield frame
  }
  const env = await loadPlugin(t, original)
  const rootStream = env.controller.follow(root("root"), new AbortController().signal)
  await rootStream.next()
  assert.deepEqual(env.sessions(), ["root"])
  const childFrames = []
  for await (const value of env.controller.follow(subagent("child"), new AbortController().signal)) {
    childFrames.push(value)
    assert.deepEqual(env.sessions(), ["root"])
  }
  assert.deepEqual(childFrames, [frame])
  await rootStream.return()
  assert.deepEqual(env.sessions(), [])
})

// An old reload's open generator may finish after the replacement owns the same pid file.
test("an after-dispose stream cannot overwrite the replacement engine", darwin, async (t) => {
  const original = async function* (request) {
    yield { type: "snapshot", id: request.address.sessionId }
  }
  const oldEngine = await loadPlugin(t, original)
  const oldStream = oldEngine.controller.follow(root("old"), new AbortController().signal)
  await oldStream.next()
  assert.deepEqual(oldEngine.sessions(), ["old"])
  oldEngine.dispose()
  assert.equal(oldEngine.controller.follow, original)

  // The replacement shares the controller and pid file, as a plugin reload does.
  const shared = await loadPlugin(t, original, { dir: oldEngine.dir, controller: oldEngine.controller })
  assert.equal(shared.file, oldEngine.file)
  const newStream = shared.controller.follow(root("new"), new AbortController().signal)
  await newStream.next()
  assert.deepEqual(shared.sessions(), ["new"])
  await oldStream.return()
  assert.deepEqual(shared.sessions(), ["new"])
  await newStream.return()
  assert.deepEqual(shared.sessions(), [])
})

// The route holds the request open. A test that only wants the immediate
// answer aborts after the first look, or a missing click would wait out the
// whole hold. The first look itself is synchronous, so an abort right after
// the call still sees a click that was already on disk.
function ask(route, signal) {
  return route.fetch({ signal }).then((response) => response.json())
}

function askOnce(route) {
  const ac = new AbortController()
  const pending = ask(route, ac.signal)
  ac.abort()
  return pending
}

// A click in agent-office names one Session for this Host's page. The page
// takes it once: a click must open exactly one window, and reading it must
// not leave a request that opens the same Session again on the next poll.
test("a click's Session is served once to the Host it names", darwin, async (t) => {
  const env = await loadPlugin(t, async function* () {})
  const marker = env.marker().startMarker
  const route = env.routes.get("/api/agent-office/jump")
  assert.deepEqual(route.methods, ["GET"])

  assert.deepEqual(await askOnce(route), {}, "no click yet")
  writeFileSync(
    env.jump,
    JSON.stringify({
      sessionId: "session-a",
      pid: process.pid,
      startMarker: marker,
      expiresAt: Date.now() + 60_000,
    }),
  )
  assert.deepEqual(await ask(route), { sessionId: "session-a" })
  assert.equal(existsSync(env.jump), false, "a served click is consumed")
  assert.deepEqual(await askOnce(route), {}, "a click opens one page, once")
})

// The page holds one request while the tab is in the background. The click
// has to answer that request: if the route only looked once, at the moment
// the page asked, the click would arrive during the wait and be missed.
test("a click arriving while the page is waiting is served on that request", darwin, async (t) => {
  const env = await loadPlugin(t, async function* () {})
  const marker = env.marker().startMarker
  const route = env.routes.get("/api/agent-office/jump")
  const ac = new AbortController()
  const timer = setTimeout(() => ac.abort(), 2000)
  const pending = ask(route, ac.signal)
  await new Promise((resolve) => setTimeout(resolve, 80))
  writeFileSync(
    env.jump,
    JSON.stringify({
      sessionId: "session-a",
      pid: process.pid,
      startMarker: marker,
      expiresAt: Date.now() + 60_000,
    }),
  )
  try {
    assert.deepEqual(await pending, { sessionId: "session-a" })
    assert.equal(existsSync(env.jump), false, "a served click is consumed")
  } finally {
    clearTimeout(timer)
  }
})

// A desktop app and a `dsh web` share DSH_HOME, and a crash can hand a pid to
// another process: only the Host the click names may open it.
test("a click for another Host or an expired one is never opened here", darwin, async (t) => {
  const env = await loadPlugin(t, async function* () {})
  const marker = env.marker().startMarker
  const route = env.routes.get("/api/agent-office/jump")
  const leave = (sessionId, pid, startMarker, expiresAt) =>
    writeFileSync(env.jump, JSON.stringify({ sessionId, pid, startMarker, expiresAt }))

  leave("their-page", process.pid + 1, marker, Date.now() + 60_000)
  assert.deepEqual(await askOnce(route), {})
  assert.equal(existsSync(env.jump), true, "left for the Host it names")

  leave("reused-pid", process.pid, marker + 1, Date.now() + 60_000)
  assert.deepEqual(await askOnce(route), {}, "another incarnation of this pid")

  // A Host that cannot name its own start (no kernel-equivalent marker)
  // must not take a click on its pid alone.
  writeFileSync(env.jump, JSON.stringify({ sessionId: "no-marker", pid: process.pid, expiresAt: Date.now() + 60_000 }))
  assert.deepEqual(await askOnce(route), {}, "a pid alone is not an incarnation")

  leave("too-late", process.pid, marker, Date.now() - 1)
  assert.deepEqual(await askOnce(route), {}, "a page opened later must not jump")
  assert.equal(existsSync(env.jump), false, "an expired click is dropped")

  writeFileSync(env.jump, "{")
  assert.deepEqual(await askOnce(route), {}, "a half-written click says nothing")
  assert.equal(existsSync(env.jump), false)
})

// What follows drives the control bridge against a DSH that keeps the rules
// read from dsh-api-session-controller 0.2.2-rc.1: one Host holds a Session's
// write lock, an unloaded Session reads as `running: false` with no queue,
// a cancel keeps the queue, a request id is accepted once, and an archived
// Session accepts messages it never runs.

const tick = (ms = 10) => new Promise((resolve) => setTimeout(resolve, ms))

function remoteError(code, message = code) {
  return Object.assign(new Error(message), { code, isDSHRemoteError: true })
}

class FakeDsh {
  stored = new Map()
  archived = []
  add(id, queue = []) {
    this.stored.set(id, { id, owner: undefined, nextTurn: [...queue], nextStep: [], seen: new Set(), cursor: 3 })
    return this.stored.get(id)
  }
}

class FakeHost {
  agents = new Map()
  listeners = new Map()
  // Every controller call that can change something, in order.
  calls = []
  background = []
  unwindMs = 20
  disposers = []

  constructor(dsh) {
    this.dsh = dsh
    this.controller = {
      state: async ({ sessionId }) => this.state(sessionId),
      wait: async ({ sessionId, timeoutMs }) => this.wait(sessionId, timeoutMs),
      prompt: async (request) => this.prompt(request),
      cancel: async ({ sessionId }) => this.cancel(sessionId),
      updateQueue: async (request) => this.updateQueue(request),
    }
  }

  emit(name, ...args) {
    for (const listener of [...(this.listeners.get(name) ?? [])]) listener(...args)
  }

  event(id, type, data) {
    this.emit("session/event", { header: { id, cwd: "/repo" } }, { type, data })
  }

  load(id) {
    const session = this.dsh.stored.get(id)
    if (session === undefined) throw remoteError("session/not-found")
    if (this.agents.has(id)) return this.agents.get(id)
    if (session.owner !== undefined) throw remoteError("session/writer-held")
    session.owner = this
    const agent = { id, session: { header: { id } }, stored: session, status: "idle", pending: [] }
    this.agents.set(id, agent)
    return agent
  }

  run(agent) {
    const { nextTurn, nextStep } = agent.stored
    agent.status = "running"
    nextStep.length = 0
    const message = nextTurn.shift()
    if (this.dsh.archived.includes(agent.id)) {
      this.event(agent.id, "turn/end", { reason: { kind: "blocked" } })
      agent.status = "idle"
    } else if (message !== undefined) {
      agent.turnOf = message.text
    }
  }

  end(id, reason = { kind: "completed" }) {
    const agent = this.agents.get(id)
    agent.pending = []
    agent.status = "idle"
    this.event(id, "turn/end", { reason })
    // A turn that ends on its own goes on to the next; a cancelled one does not.
    if (agent.stored.nextTurn.length > 0 && reason.kind !== "aborted") this.run(agent)
  }

  state(id) {
    const agent = this.agents.get(id)
    if (agent === undefined) {
      if (!this.dsh.stored.has(id)) throw remoteError("session/not-found")
      return { cursor: this.dsh.stored.get(id).cursor, active: false, running: false, queue: null, pendingInput: [] }
    }
    const item = (message, placement) => ({ ...message, placement, content: [{ type: "text", text: message.text }] })
    return {
      cursor: agent.stored.cursor,
      active: true,
      running: agent.status === "running",
      queue: [
        ...agent.stored.nextTurn.map((m) => item(m, "queued")),
        ...agent.stored.nextStep.map((m) => item(m, "context")),
      ],
      pendingInput: [...agent.pending],
    }
  }

  async wait(id, timeoutMs) {
    const until = Date.now() + timeoutMs
    for (;;) {
      const state = this.state(id)
      if (state.pendingInput.length > 0) return { reason: "input-required", state }
      if (!state.running) return { reason: "idle", state }
      if (Date.now() >= until) return { reason: "timeout", state }
      await tick(5)
    }
  }

  prompt({ requestId, sessionId, mode, content }) {
    this.calls.push(["prompt", requestId, content[0].text])
    assert.equal(mode, "queue")
    const agent = this.load(sessionId)
    if (!agent.stored.seen.has(requestId)) {
      agent.stored.seen.add(requestId)
      agent.stored.nextTurn.push({ id: `m-${requestId}`, rpcId: requestId, text: content[0].text })
      if (agent.status === "idle") this.run(agent)
    }
    return { accepted: true }
  }

  cancel(id) {
    this.calls.push(["cancel", id])
    const agent = this.agents.get(id)
    if (agent === undefined) throw remoteError("session/not-found")
    if (agent.status === "running") {
      setTimeout(() => this.end(id, { kind: "aborted", reason: { kind: "user" } }), this.unwindMs).unref()
    }
    return { accepted: true }
  }

  updateQueue({ sessionId, itemId, action }) {
    assert.equal(action.kind, "remove")
    let agent
    try {
      agent = this.load(sessionId)
    } catch (error) {
      throw error.code === "session/not-found" ? remoteError("session/queue-item-not-found") : error
    }
    const at = agent.stored.nextTurn.findIndex((m) => m.id === itemId)
    if (at < 0) throw remoteError("session/queue-item-not-found")
    agent.stored.nextTurn.splice(at, 1)
    this.calls.push(["remove", itemId])
    return { accepted: true }
  }

  async mount(t, dir, control) {
    const plugin = await import(`${pathToFileURL(writePlugin(dir, control)).href}?${Math.random()}`)
    const on = (name, listener) => {
      const list = this.listeners.get(name) ?? []
      this.listeners.set(name, [...list, listener])
      return () => this.listeners.set(name, this.listeners.get(name).filter((l) => l !== listener))
    }
    const effect = (register) => {
      const dispose = register()
      if (typeof dispose === "function") this.disposers.push(dispose)
    }
    const sessionController = new Proxy(this.controller, {
      get: (controller, key) =>
        key !== "prompt" || controller.prompt === undefined
          ? controller[key]
          : (request, signal) => {
              prompted.get(dir).add(request.requestId)
              return controller.prompt(request, signal)
            },
    })
    const scope = {
      sessionController,
      on,
      effect,
      get: (name) => (name === "workspaceRegistry" ? { archivedSessionIds: this.dsh.archived } : undefined),
      events: {
        dispatch: () => (this.background === undefined ? [] : [() => {}]),
      },
      waterfall: async (_name, { sessionId }, next) => [
        ...(this.agents.get(sessionId)?.status === "running" ? [{ kind: "turn" }] : []),
        ...this.background,
        ...(await next()),
      ],
    }
    plugin.apply({
      agents: { list: () => [], get: (id) => this.agents.get(id) },
      on,
      effect,
      inject(services, callback) {
        if (services[0] === "sessionController") callback(scope)
      },
    })
    t.after(() => this.dispose())
    return this
  }

  dispose() {
    for (const cleanup of this.disposers.splice(0).reverse()) cleanup()
  }
}

// The office may send a message again, under a new id, on every code but
// `unknown`. So this holds at the end of every test here, not just in one.
function provesNotSent(dir, prompted) {
  for (const name of readdirSync(join(dir, "control")).filter((n) => n.endsWith(".result.json"))) {
    const { id, code } = JSON.parse(readFileSync(join(dir, "control", name), "utf8"))
    if (code !== null && code !== "unknown") {
      assert.equal(prompted.has(`agent-office-${id}`), false, `${name} says ${code}, but prompt was called`)
    }
  }
}

// Every request id `controller.prompt` was called with, by test directory.
const prompted = new Map()

function controlDir(t) {
  const dir = mkdtempSync(join(tmpdir(), "agent-office-dsh-control-"))
  prompted.set(dir, new Set())
  t.after(() => {
    try {
      provesNotSent(dir, prompted.get(dir))
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })
  mkdirSync(join(dir, "control"))
  return dir
}

async function oneHost(t, id = "s1", queue = []) {
  const dir = controlDir(t)
  const dsh = new FakeDsh()
  dsh.add(id, queue)
  const host = await new FakeHost(dsh).mount(t, dir)
  return { dir, dsh, host, agent: host.load(id) }
}

const stemOf = ({ id, op }) => (op === "state" ? `${id}.state.1` : `${id}.${op}`)
const inControl = (dir, request, suffix = "") => join(dir, "control", `${stemOf(request)}${suffix}.json`)

function put(dir, request) {
  const file = inControl(dir, request)
  writeFileSync(`${file}.tmp`, JSON.stringify({ v: 1, expiresAt: Date.now() + 10_000, ...request }))
  renameSync(`${file}.tmp`, file)
}

async function answer(dir, request, ms = 6000) {
  const file = inControl(dir, request, ".result")
  for (const until = Date.now() + ms; Date.now() < until; await tick()) {
    if (existsSync(file)) {
      const result = JSON.parse(readFileSync(file, "utf8"))
      assert.equal(result.id, request.id)
      assert.equal(result.op, request.op)
      assert.equal(result.sessionId, request.sessionId)
      assert.equal(result.ok, result.code === null, "a code is exactly what makes a failure")
      return result
    }
  }
  assert.fail(`no answer to ${stemOf(request)}`)
}

function ask1(dir, request) {
  put(dir, { sessionId: "s1", ...request })
  return answer(dir, { sessionId: "s1", ...request })
}

const prompts = (host) => host.calls.filter(([name]) => name === "prompt")

// A message must never land in the middle of a turn nobody stopped, and one
// for an idle Session must land exactly once, under the operation's own id.
test("say is refused while the Session is busy and delivered once it is idle", async (t) => {
  const { dir, host, agent } = await oneHost(t)
  agent.status = "running"
  const busy = await ask1(dir, { id: "op-1", op: "say", text: "hi" })
  assert.equal(busy.code, "busy")
  assert.equal(busy.running, true)
  assert.equal(busy.accepted, false)
  assert.deepEqual(host.calls, [])

  host.end("s1")
  const sent = await ask1(dir, { id: "op-2", op: "say", text: "hi" })
  assert.equal(sent.ok, true)
  assert.equal(sent.accepted, true)
  assert.equal(sent.running, true)
  assert.equal(sent.cursor, 3)
  assert.deepEqual(host.calls, [["prompt", "agent-office-op-2", "hi"]])
})

// An approval or a question keeps the turn running. Saying "busy" would hide
// that only a person can move it on.
test("say is refused while the Session waits for input, as waiting and not busy", async (t) => {
  const { dir, host, agent } = await oneHost(t)
  agent.status = "running"
  agent.pending = ["approval"]
  const got = await ask1(dir, { id: "op", op: "say", text: "hi" })
  assert.equal(got.code, "waiting")
  assert.deepEqual(got.pendingInput, ["approval"])
  assert.deepEqual(host.calls, [])
})

// DSH would run the old queue first, so this message would not be what the
// Session does next. Not knowing about background work is not "none".
test("say is refused over a queue or background work, known or not", async (t) => {
  const { dir, host, agent } = await oneHost(t, "s1", [{ id: "m1", rpcId: "web-1", text: "theirs" }])
  const queued = await ask1(dir, { id: "op-1", op: "say", text: "hi" })
  assert.equal(queued.code, "queue_pending")
  assert.equal(queued.queueRemaining, 1)
  agent.stored.nextTurn.length = 0

  const secret = "curl -H token=secret"
  host.background = [{ kind: "job", items: [{ id: "j1", label: secret }] }]
  const working = await ask1(dir, { id: "op-2", op: "say", text: "hi" })
  assert.equal(working.code, "background")
  assert.deepEqual(working.activity, [{ kind: "job", count: 1 }])
  assert.doesNotMatch(readFileSync(inControl(dir, { id: "op-2", op: "say" }, ".result"), "utf8"), /secret/)

  host.background = undefined // nothing in this Host answers the question
  const unknown = await ask1(dir, { id: "op-3", op: "say", text: "hi" })
  assert.equal(unknown.code, "background")
  assert.equal(unknown.activity, null)
  assert.deepEqual(host.calls, [])

  // A schedule may never fire: waiting for it would refuse every message.
  host.background = [{ kind: "schedule", items: [{ id: "t1", label: "daily" }] }]
  agent.stored.nextStep.push({ id: "c1", text: "context DSH adds to a turn" })
  assert.equal((await ask1(dir, { id: "op-4", op: "say", text: "hi" })).ok, true)
})

// DSH accepts a message for an archived Session and never runs it, which would
// read as delivered. A redirect must find out before it stops anything.
test("an archived Session is never prompted, or stopped for a redirect", async (t) => {
  const { dir, dsh, host, agent } = await oneHost(t)
  dsh.archived = ["s1"]
  assert.equal((await ask1(dir, { id: "op", op: "say", text: "hi" })).code, "host_archived")
  agent.status = "running"
  const redirected = await ask1(dir, { id: "op", op: "redirect", text: "hi" })
  assert.equal(redirected.code, "host_archived")
  assert.equal(redirected.interrupted, null)
  assert.deepEqual(host.calls, [])
})

// Cancelling ends only the current turn. What the office had queued has to go
// first, or the Session starts again on the next message.
test("stop takes out the office's queued messages first, then cancels and confirms", async (t) => {
  const { dir, host, agent } = await oneHost(t, "s1", [
    { id: "m1", rpcId: "agent-office-old-1", text: "one" },
    { id: "m2", rpcId: "agent-office-old-2", text: "two" },
  ])
  agent.status = "running"
  // A prompt for approval is withdrawn only as the turn unwinds: seeing it
  // once more is not a Session that has stopped.
  agent.pending = ["approval"]
  host.unwindMs = 150
  const got = await ask1(dir, { id: "op", op: "stop" })
  assert.equal(got.ok, true, got.error)
  assert.deepEqual(host.calls, [["remove", "m1"], ["remove", "m2"], ["cancel", "s1"]])
  assert.equal(got.queueRemoved, 2)
  assert.equal(got.queueRemaining, 0)
  assert.equal(got.running, false)
  assert.equal(got.interrupted, true)
  assert.deepEqual(got.activity, [])
})

// The user's own queue is not ours to drop, and stopping the turn while it
// stays would not stop the Session. So it is refused before any cancel.
test("stop refuses over the user's queued messages and cancels nothing", async (t) => {
  const { dir, host, agent } = await oneHost(t, "s1", [
    { id: "m1", rpcId: "agent-office-old", text: "ours" },
    { id: "m2", rpcId: "web-1", text: "theirs" },
  ])
  agent.status = "running"
  for (const op of ["stop", "redirect"]) {
    const got = await ask1(dir, { id: "op", op, ...(op === "redirect" ? { text: "go" } : {}) })
    assert.equal(got.code, "queue_pending")
    assert.equal(got.interrupted, null, "nothing was cancelled")
    assert.equal(got.queueRemaining, 2)
    assert.equal(got.running, true)
  }
  assert.deepEqual(host.calls, [])
})

// "Stopped it" must not be said of a Session that had already finished.
test("a stop says whether it really cut a turn off", async (t) => {
  const { dir, host, agent } = await oneHost(t)
  const idle = await ask1(dir, { id: "op-1", op: "stop" })
  assert.equal(idle.ok, true)
  assert.equal(idle.interrupted, false)

  agent.status = "running"
  host.controller.cancel = async () => {
    host.end("s1", { kind: "completed" })
    return { accepted: true }
  }
  const late = await ask1(dir, { id: "op-2", op: "stop" })
  assert.equal(late.ok, true)
  assert.equal(late.interrupted, false, "the turn completed before the cancel reached it")
})

// A turn that does not unwind may still stop later, so neither "stopped" nor
// "not cut off" can be said of it, and a message must not join it.
test("a cancel that is never confirmed is a timeout with interrupted unknown", async (t) => {
  const { dir, host, agent } = await oneHost(t)
  agent.status = "running"
  host.unwindMs = 60_000
  const unwinding = t.mock.method(host, "end", () => {})
  for (const op of ["stop", "redirect"]) {
    const got = await ask1(dir, { id: `op-${op}`, op, ...(op === "redirect" ? { text: "go" } : {}) })
    assert.equal(got.code, "stop_timeout")
    assert.equal(got.interrupted, null)
    assert.equal(got.running, true)
    assert.equal(got.accepted, false)
  }
  assert.equal(unwinding.mock.callCount(), 0)
  assert.deepEqual(host.calls, [["cancel", "s1"], ["cancel", "s1"]])
})

// Background work outlives a cancelled turn. Stopping is still true, but it
// has to come with what is left, and not knowing must not read as none.
test("a stop reports the background work it leaves, and null when it cannot tell", async (t) => {
  const { dir, host } = await oneHost(t)
  host.background = [{ kind: "subagent", items: [{}, {}] }]
  const left = await ask1(dir, { id: "op-1", op: "stop" })
  assert.equal(left.ok, true)
  assert.deepEqual(left.activity, [{ kind: "subagent", count: 2 }])
  host.background = undefined
  assert.equal((await ask1(dir, { id: "op-2", op: "stop" })).activity, null)
})

// A message typed in DSH while the turn unwinds stays queued, and would run
// before the new one. The turn was stopped; the message must not be sent.
test("a message queued during a redirect's stop keeps it from sending", async (t) => {
  const { dir, host, agent } = await oneHost(t)
  agent.status = "running"
  const { cancel } = host.controller
  host.controller.cancel = async (request) => {
    const accepted = await cancel(request)
    agent.stored.nextTurn.push({ id: "m1", rpcId: "web-1", text: "typed meanwhile" })
    return accepted
  }
  const queued = await ask1(dir, { id: "op-1", op: "redirect", text: "go" })
  assert.equal(queued.code, "queue_pending")
  assert.equal(queued.interrupted, true)
  assert.equal(queued.running, false)
  assert.equal(queued.queueRemaining, 1)
  assert.deepEqual(host.calls, [["cancel", "s1"]])
})

// The old turn was cut off, so `interrupted` is true, and yet the Session is
// running: anyone who took that for "stopped" would say so of a live agent.
// Nor may the new turn be cancelled, as it can be one the user just started.
test("a new turn after the cancel is a stop_timeout, interrupted but not stopped", async (t) => {
  const { dir, host, agent } = await oneHost(t)
  const { wait } = host.controller
  for (const op of ["stop", "redirect"]) {
    agent.status = "running"
    host.controller.wait = async (request) => {
      const waited = await wait(request)
      agent.status = "running" // a new turn, right after DSH said idle
      return waited
    }
    const got = await ask1(dir, { id: `op-${op}`, op, ...(op === "redirect" ? { text: "go" } : {}) })
    assert.equal(got.ok, false)
    assert.equal(got.code, "stop_timeout")
    assert.equal(got.interrupted, true)
    assert.equal(got.running, true)
    assert.equal(got.accepted, false)
  }
  assert.deepEqual(host.calls, [["cancel", "s1"], ["cancel", "s1"]], "each request cancels once")
})

// Redirect is one operation: the turn ends, then the message runs in the same
// Session. The order is the point, or the message joins the old turn.
test("redirect stops the turn, then sends to the same Session", async (t) => {
  const { dir, host, agent } = await oneHost(t, "s1", [{ id: "m1", rpcId: "agent-office-old", text: "old" }])
  agent.status = "running"
  agent.pending = ["question"]
  const got = await ask1(dir, { id: "op", op: "redirect", text: "do this instead" })
  assert.equal(got.ok, true, got.error)
  assert.equal(got.interrupted, true)
  assert.equal(got.accepted, true)
  assert.deepEqual(host.calls, [
    ["remove", "m1"],
    ["cancel", "s1"],
    ["prompt", "agent-office-op", "do this instead"],
  ])
  assert.equal(agent.turnOf, "do this instead")
})

// Work that outlives the cancel would run beside the new message. The caller
// has to learn both halves: it was stopped, and nothing was sent.
test("a redirect over remaining or unknown work stops but does not send", async (t) => {
  const { dir, host, agent } = await oneHost(t)
  for (const [id, background] of [["op-1", [{ kind: "subagent", items: [{}] }]], ["op-2", undefined]]) {
    agent.status = "running"
    host.background = background
    const got = await ask1(dir, { id, op: "redirect", text: "go" })
    assert.equal(got.code, "leftover")
    assert.equal(got.interrupted, true)
    assert.equal(got.running, false)
    assert.equal(got.accepted, false)
    assert.deepEqual(got.activity, background === undefined ? null : [{ kind: "subagent", count: 1 }])
  }
  assert.deepEqual(prompts(host), [])

  // A cancelled turn's own child can take a moment longer than the turn.
  agent.status = "running"
  host.background = [{ kind: "subagent", items: [{}] }]
  setTimeout(() => (host.background = []), 400)
  assert.equal((await ask1(dir, { id: "op-3", op: "redirect", text: "go" })).ok, true)
})

// Two Hosts can share a DSH_HOME. The one without the Session reads it as
// `running: false`, and must neither answer first nor call that stopped.
test("the Host that has the Session loaded handles the request", async (t) => {
  const dir = controlDir(t)
  const dsh = new FakeDsh()
  dsh.add("s1")
  const other = await new FakeHost(dsh).mount(t, dir)
  const owner = await new FakeHost(dsh).mount(t, dir)
  owner.load("s1").status = "running"
  const got = await ask1(dir, { id: "op", op: "stop" })
  assert.equal(got.ok, true, got.error)
  assert.equal(got.interrupted, true)
  assert.deepEqual(owner.calls, [["cancel", "s1"]])
  assert.deepEqual(other.calls, [])
  assert.equal(other.agents.size, 0)
})

// The Host with the Session may run an old plugin and never take the request.
// The write lock then tells the other one that it knows nothing.
test("a Host without the Session never reports it as stopped or sends to it", async (t) => {
  const dir = controlDir(t)
  const dsh = new FakeDsh()
  dsh.add("s1")
  const old = new FakeHost(dsh) // has the Session, without this plugin
  old.load("s1").status = "running"
  const host = await new FakeHost(dsh).mount(t, dir)

  const state = await ask1(dir, { id: "op", op: "state" })
  assert.equal(state.ok, true)
  assert.equal(state.active, false)
  assert.equal(state.running, null, "not loaded here is not `not running`")
  assert.equal(state.queueRemaining, null)
  assert.equal(state.activity, null)

  for (const [op, text] of [["stop"], ["say", "hi"], ["redirect", "hi"]]) {
    const got = await ask1(dir, { id: "op", op, ...(text ? { text } : {}) })
    assert.equal(got.code, "locked", op)
    assert.equal(got.running, null, op)
  }
  assert.deepEqual(host.calls, [])
  assert.deepEqual(old.calls, [])
})

// After DSH restarts, every Session is unloaded. They still take messages and
// can be confirmed stopped, once the write lock proves nobody runs them. One
// DSH does not have is an error, not a stopped Session.
test("an unloaded Session is loaded for say and stop, never for state", async (t) => {
  const dir = controlDir(t)
  const dsh = new FakeDsh()
  dsh.add("s1")
  dsh.add("s2", [{ id: "m1", rpcId: "agent-office-old", text: "left from before" }]).cursor = -1
  const host = await new FakeHost(dsh).mount(t, dir)
  const state = await ask1(dir, { id: "op", op: "state" })
  assert.equal(state.active, false)
  assert.equal(host.agents.size, 0, "asking must not load it")

  const all = [
    { id: "op-a", op: "say", sessionId: "s1", text: "hi" },
    { id: "op-b", op: "stop", sessionId: "s2" },
    { id: "op-c", op: "stop", sessionId: "gone" },
    { id: "op-d", op: "say", sessionId: "gone", text: "hi" },
  ]
  for (const request of all) put(dir, request)
  const [said, stopped, gone, unsaid] = await Promise.all(all.map((request) => answer(dir, request)))
  assert.equal(said.accepted, true, said.error)
  assert.equal(stopped.ok, true, stopped.error)
  assert.equal(stopped.interrupted, false)
  assert.equal(stopped.queueRemoved, 1)
  assert.equal(stopped.cursor, null, "an empty log's -1 would not parse on the other side")
  assert.equal(gone.code, "no_such_task")
  assert.equal(unsaid.code, "no_such_task")
  assert.equal(prompts(host).length, 1)
})

// Its sender has already been told that nothing happened, so a Host that
// starts later, or loads slowly, must not act on it.
test("an expired request never runs, even when it expires while the Session loads", async (t) => {
  const dir = controlDir(t)
  const dsh = new FakeDsh()
  dsh.add("s1")
  const old = { id: "op-1", op: "say", sessionId: "s1", text: "hi" }
  put(dir, { ...old, expiresAt: Date.now() - 1 })
  const host = await new FakeHost(dsh).mount(t, dir)
  assert.equal((await answer(dir, old)).code, "host_down")
  assert.equal(host.agents.size, 0)
  assert.equal(existsSync(inControl(dir, old)), false, "it holds the message")

  const { updateQueue } = host.controller
  host.controller.updateQueue = async (request) => {
    await tick(700)
    return updateQueue(request)
  }
  const slow = { id: "op-2", op: "say", sessionId: "s1", text: "hi" }
  put(dir, { ...slow, expiresAt: Date.now() + 2000 })
  assert.equal((await answer(dir, slow)).code, "host_down")
  assert.equal(host.agents.size, 1, "it expired after the load")
  assert.deepEqual(host.calls, [])
})

// The office takes the request back when it gives up. Acting after that would
// deliver a message its sender was told to check on.
test("a request taken back while its Host was busy never runs", async (t) => {
  const { dir, host, agent } = await oneHost(t)
  agent.status = "running"
  host.unwindMs = 300
  const stop = { id: "op-1", op: "stop", sessionId: "s1" }
  const say = { id: "op-2", op: "say", sessionId: "s1", text: "hi" }
  put(dir, stop)
  put(dir, say)
  while (!existsSync(inControl(dir, say, ".claim"))) await tick()
  rmSync(inControl(dir, say))
  assert.equal((await answer(dir, stop)).ok, true)
  const file = inControl(dir, say, ".result")
  while (!existsSync(file)) await tick()
  assert.equal(JSON.parse(readFileSync(file, "utf8")).code, "host_down")
  assert.deepEqual(prompts(host), [])

  // Likewise between the two halves of a redirect: the stop stands.
  agent.status = "running"
  const redirect = { id: "op-3", op: "redirect", sessionId: "s1", text: "go" }
  put(dir, redirect)
  while (host.calls.length < 2) await tick(5)
  rmSync(inControl(dir, redirect))
  const got = await answer(dir, redirect)
  assert.equal(got.code, "wake_failed")
  assert.equal(got.interrupted, true)
  assert.deepEqual(prompts(host), [])
})

// DSH drops a repeated request id, but nothing in it stops a second cancel.
// Neither a resent request, a second Host nor a restart may run one again.
test("one request runs once, across a resend, two Hosts and a restart", async (t) => {
  const { dir, dsh, host } = await oneHost(t)
  const second = await new FakeHost(dsh).mount(t, dir)
  const say = { id: "op", op: "say", sessionId: "s1", text: "hi" }
  put(dir, say)
  await answer(dir, say)
  host.end("s1")
  put(dir, say)
  put(dir, { id: "op", op: "stop", sessionId: "s1" })
  assert.equal((await answer(dir, { id: "op", op: "stop", sessionId: "s1" })).ok, true, "another step of the same operation")
  await tick(400)
  host.dispose()
  second.dispose()
  const restarted = new FakeHost(dsh)
  dsh.stored.get("s1").owner = undefined
  restarted.load("s1")
  await restarted.mount(t, dir)
  await tick(400)
  assert.deepEqual([...host.calls, ...second.calls, ...restarted.calls], [
    ["prompt", "agent-office-op", "hi"],
    ["cancel", "s1"],
  ])
})

// With its answer lost, a claim is all that shows the request ran. Running it
// again to find out would be the double send it guards against.
test("a claim without a result is never taken over", async (t) => {
  const { dir, host } = await oneHost(t)
  const say = { id: "op", op: "say", sessionId: "s1", text: "hi" }
  writeFileSync(inControl(dir, say, ".claim"), JSON.stringify({ pid: 2147483647 }))
  put(dir, say)
  await tick(600)
  assert.equal(existsSync(inControl(dir, say, ".result")), false)
  assert.deepEqual(host.calls, [])
})

// The office resends on every code but unknown, and an error from DSH can
// come after it queued the message. So no error may count as a refusal, not
// even one DSH also gives before queueing.
test("every failure after prompt was called is unknown, whatever DSH says", async (t) => {
  const { dir, host } = await oneHost(t)
  const { prompt } = host.controller
  const codes = ["gateway/bad-request", "session/not-found", "session/writer-held", "session/agent-busy", undefined]
  for (const op of ["say", "redirect"]) {
    for (const [i, code] of codes.entries()) {
      host.controller.prompt = async () => {
        throw code === undefined ? new Refused() : remoteError(code)
      }
      const got = await ask1(dir, { id: `op-${i}`, op, text: "hi" })
      assert.equal(got.code, "unknown", `${op} ${code}`)
      assert.equal(got.accepted, false)
    }
  }

  host.controller.prompt = async () => ({})
  assert.equal((await ask1(dir, { id: "op-a", op: "say", text: "hi" })).code, "unknown")

  // Once accepted, nothing read afterwards may turn it into a failure.
  host.controller.prompt = async (request) => {
    const accepted = await prompt(request)
    host.controller.state = async () => {
      throw new Error("disposed")
    }
    return accepted
  }
  const sent = await ask1(dir, { id: "op-b", op: "say", text: "hi" })
  assert.equal(sent.ok, true)
  assert.equal(sent.accepted, true)
  assert.equal(sent.running, null, "what it was before the message is not how it is now")
})

// Not one of ours: it only looks like a refusal the plugin would give.
class Refused extends Error {
  code = "busy"
}

// A stop that failed half way is not "nothing happened".
test("a DSH failure is unknown only once something was changed", async (t) => {
  const { dir, host, agent } = await oneHost(t)
  agent.status = "running"
  const { wait, state } = host.controller
  host.controller.wait = async () => {
    throw new Error("observation ended")
  }
  const half = await ask1(dir, { id: "op-1", op: "stop" })
  assert.equal(half.code, "unknown")
  assert.deepEqual(host.calls, [["cancel", "s1"]])
  host.controller.wait = wait
  host.controller.state = async () => {
    throw new Error("cannot read")
  }
  assert.equal((await ask1(dir, { id: "op-2", op: "stop" })).code, "host_down")
  host.controller.state = state
  delete host.controller.cancel
  assert.equal((await ask1(dir, { id: "op-3", op: "stop" })).code, "unsupported")
})

// The file name is what the claim locks, so it has to match what would run.
test("a malformed request is refused before it can reach DSH", async (t) => {
  const { dir, host } = await oneHost(t)
  const bad = [
    ["a.say", { id: "a", op: "say", sessionId: "s1", text: "  " }],
    ["b.say", { id: "other", op: "say", sessionId: "s1", text: "hi" }],
    ["c.stop", { id: "c", op: "redirect", sessionId: "s1", text: "hi" }],
    ["d.close", { id: "d", op: "close", sessionId: "s1" }],
    ["e.stop", { id: "e", op: "stop", sessionId: "s1", expiresAt: "soon" }],
    ["f.stop", { id: "f", op: "stop", sessionId: "s1", v: 2 }],
  ]
  for (const [stem, request] of bad) {
    const file = join(dir, "control", `${stem}.json`)
    writeFileSync(`${file}.tmp`, JSON.stringify({ v: 1, expiresAt: Date.now() + 10_000, ...request }))
    renameSync(`${file}.tmp`, file)
  }
  for (const [stem] of bad) {
    const file = join(dir, "control", `${stem}.result.json`)
    while (!existsSync(file)) await tick()
    assert.equal(JSON.parse(readFileSync(file, "utf8")).code, "bad_request", stem)
  }
  assert.deepEqual(host.calls, [])
})

// While Hosts are being upgraded, one that knows only `dispatch/` runs beside
// the new office. It must leave control requests alone for a new one.
test("a plugin that knows only dispatch never touches a control request", async (t) => {
  const dir = controlDir(t)
  const dsh = new FakeDsh()
  dsh.add("s1")
  const old = new FakeHost(dsh)
  old.load("s1")
  await old.mount(t, dir, join(dir, "elsewhere"))
  const stop = { id: "op", op: "stop", sessionId: "s1" }
  put(dir, stop)
  await tick(700)
  assert.deepEqual(readdirSync(join(dir, "control")), ["op.stop.json"])
  assert.deepEqual(readdirSync(join(dir, "dispatch")), [])
  assert.deepEqual(old.calls, [])
})

// A claim that names no process hides its Host's death, and the office then
// waits forever. The marker tells a reused pid from the Host itself. This
// needs a real process, for the pid in the file to be another one than ours.
test("both bridges' claims name the Host process and outlive it", darwin, async (t) => {
  const dir = controlDir(t)
  mkdirSync(join(dir, "dispatch"))
  const pluginPath = writePlugin(dir)
  const hostPath = join(dir, "host.mjs")
  writeFileSync(
    hostPath,
    `import { apply } from ${JSON.stringify(pathToFileURL(pluginPath).href)}
const never = () => new Promise(() => {})
const controller = { create: never, state: never, prompt: never, cancel: never, updateQueue: never, wait: never }
const scope = { sessionController: controller, effect: (f) => f(), on: () => () => {}, get: () => undefined }
apply({
  agents: { list: () => [], get: () => ({}) }, on() {}, effect() {},
  inject: (services, callback) => services[0] === "sessionController" && callback(scope),
})
setInterval(() => {}, 1000)`,
  )
  const host = spawn(process.execPath, [hostPath], { stdio: "ignore" })
  t.after(() => host.kill("SIGKILL"))
  put(dir, { id: "op", op: "stop", sessionId: "s1" })
  writeFileSync(
    join(dir, "dispatch", "d1.json"),
    JSON.stringify({ id: "d1", role: "qa", cwd: "/repo", prompt: "", submit: false, expiresAt: Date.now() + 10_000 }),
  )
  const claims = [join(dir, "control", "op.stop.claim.json"), join(dir, "dispatch", "d1.claim.json")]
  for (const claim of claims) {
    let text = ""
    for (const until = Date.now() + 5000; !text && Date.now() < until; await tick()) {
      if (existsSync(claim)) text = readFileSync(claim, "utf8")
    }
    const { pid, startMarker } = JSON.parse(text)
    assert.equal(pid, host.pid)
    const started = execFileSync("ps", ["-p", String(host.pid), "-o", "lstart="], {
      encoding: "utf8",
      env: { ...process.env, LC_ALL: "C" },
    }).trim()
    assert.equal(startMarker, Math.floor(Date.parse(started) / 1000))
    assert.equal(statSync(claim).mode & 0o777, 0o600)
  }
  const exited = new Promise((resolve) => host.on("exit", resolve))
  host.kill("SIGKILL")
  await exited
  for (const claim of claims) assert.equal(existsSync(claim), true, "the office reads it to learn the Host died")
})

function transcript(dir, id) {
  return readFileSync(join(dir, "transcripts", `${id}.jsonl`), "utf8")
    .trim()
    .split("\n")
    .map((line) => JSON.parse(line))
}

// The reply is what the phone reads and where a question for the reader is.
// DSH moved it into `data.message`, and reading only the old place logged none.
test("replies are logged from both shapes, with their time and only their text", async (t) => {
  const { dir, host } = await oneHost(t)
  host.event("s1", "assistant/message", {
    message: {
      content: [
        { type: "reasoning", text: "private thoughts" },
        { type: "text", text: "Done." },
        { type: "tool-call", id: "c1", name: "write", arguments: { content: "file body" } },
        { type: "text", text: "问：哪一个？" },
      ],
    },
  })
  host.event("s1", "assistant/message", { content: [{ type: "text", text: "old shape" }] })
  host.event("s1", "tool/result", { message: { toolCallId: "c1", content: [{ type: "text", text: "tool output" }] } })
  const lines = transcript(dir, "s1")
  assert.deepEqual(
    lines.filter((l) => l.type === "assistant").map((l) => l.message.content),
    [
      [{ type: "text", text: "Done.\n\n问：哪一个？" }], // still a paragraph of its own
      [{ type: "text", text: "old shape" }],
    ],
  )
  for (const line of lines.slice(0, 2)) assert.equal(new Date(line.timestamp).toISOString(), line.timestamp)
  assert.doesNotMatch(JSON.stringify(lines), /private thoughts|file body|tool output/)
})

// A question ends the reply, so a cut must keep the end. One in the middle of
// a character would put a broken one in front of the reader.
test("a long reply keeps its end, within 64 KB of whole characters", async (t) => {
  const { dir, host } = await oneHost(t)
  const exact = "a".repeat(64 * 1024)
  const texts = [exact, ...["", "a", "ab", "abc"].map((pad) => `${"字🙂".repeat(20_000)}${pad}问：选哪个？`)]
  for (const text of texts) host.event("s1", "assistant/message", { message: { content: [{ type: "text", text }] } })
  const logged = transcript(dir, "s1").map((l) => l.message.content[0].text)
  assert.equal(logged[0], exact)
  logged.slice(1).forEach((text, i) => {
    assert.ok(Buffer.byteLength(text) <= 64 * 1024)
    assert.ok(Buffer.byteLength(text) > 64 * 1024 - 4)
    assert.ok(text.startsWith("…\n"))
    assert.ok(texts[i + 1].endsWith(text.slice(2)), "only whole characters of the original")
    assert.doesNotMatch(text, /\ufffd/)
  })
})

// The office tells done, stopped and failed apart by this line alone. An
// ending it does not know must never read as success, and neither may a Host
// shutting down read as someone stopping the Session.
test("every turn's end is logged with its reason", async (t) => {
  const { dir, host } = await oneHost(t)
  const reasons = [
    { kind: "completed" },
    { kind: "max-tokens" },
    { kind: "blocked" },
    { kind: "error", error: { message: "key sk-secret was refused" } },
    { kind: "aborted", reason: { kind: "user" } },
    { kind: "aborted", reason: { kind: "disposed" } },
    { kind: "interrupted" },
    undefined,
  ]
  for (const reason of reasons) host.event("s1", "turn/end", { turn: 1, reason })
  const lines = transcript(dir, "s1")
  assert.deepEqual(
    lines.map(({ type, event, reason, cause }) => [type, event, reason, cause]),
    [
      ["completed"],
      ["max-tokens"],
      ["blocked"],
      ["error"],
      ["aborted", "user"],
      ["aborted", "disposed"],
      ["error"],
      ["error"],
    ].map(([reason, cause]) => ["agent-office", "turn_end", reason, cause]),
  )
  for (const line of lines) assert.equal(new Date(line.timestamp).toISOString(), line.timestamp)
  assert.doesNotMatch(JSON.stringify(lines), /sk-secret/)
})
