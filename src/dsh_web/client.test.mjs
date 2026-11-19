import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import test from "node:test"
import vm from "node:vm"

const source = readFileSync(new URL("./client.js", import.meta.url), "utf8")

// The Host's route, as the Host serves it: a change to one side without the
// other would leave every click opening nothing.
const JUMP_URL = "/api/agent-office/jump"

// The module's exports, loaded the way the page's loader does it.
function module() {
	const registrations = []
	const window = {
		__ModuleLoader__: {
			load(definition) {
				registrations.push(definition)
			},
		},
	}
	const context = vm.createContext({ window })
	new vm.Script(source, { filename: "client.js" }).runInContext(context)
	assert.equal(registrations.length, 1)
	return { definition: registrations[0], client: registrations[0].factory() }
}

// A page running the module's `apply`: each request is answered from
// `answers` in order (`{ sessionId }`, `{}`, `{ fails: true }`, or
// `{ hang: true }`). A quick empty answer or a failure arms a timer; the
// test fires that timer to let the page ask again. A hung answer resolves
// only when the page aborts it.
function page(answers = []) {
	const registrations = []
	const opened = []
	const fetches = []
	const timers = []
	const effects = []
	const context = vm.createContext({
		window: {
			__ModuleLoader__: {
				load(definition) {
					registrations.push(definition)
				},
			},
		},
		// A vm context has no AbortController of its own. The page does: it
		// is a browser, and the request has to be abortable when the page goes.
		AbortController,
		fetch: (url, init) => {
			fetches.push({ url, init })
			const answer = answers.length > 0 ? answers.shift() : {}
			if (answer.hang) {
				return new Promise((resolve, reject) => {
					const fail = () => reject(new Error("aborted"))
					if (init?.signal?.aborted) {
						fail()
						return
					}
					init?.signal?.addEventListener("abort", fail, { once: true })
				})
			}
			return (async () => {
				if (answer.fails) throw new Error("no answer")
				return { ok: true, json: async () => answer }
			})()
		},
		setTimeout: (callback) => {
			timers.push(callback)
		},
	})
	new vm.Script(source, { filename: "client.js" }).runInContext(context)
	assert.equal(registrations.length, 1)
	registrations[0].factory().apply({
		uiWorkspace: {
			openSession(id) {
				opened.push(id)
			},
		},
		effect(callback) {
			const dispose = callback()
			if (typeof dispose === "function") effects.push(dispose)
		},
	})
	return {
		opened,
		fetches,
		timers,
		unload() {
			for (const dispose of effects.splice(0).reverse()) dispose()
		},
	}
}

// Let the request in flight settle, and the next one start, without firing a
// retry timer. A held request returns on its own; only a miss waits.
async function flush() {
	for (let i = 0; i < 8; i += 1) await new Promise((resolve) => setImmediate(resolve))
}

// The retry after a miss. Firing it is the page's next ask.
async function fire(page) {
	const next = page.timers.shift()
	assert.equal(typeof next, "function", "a miss must wait before asking again")
	next()
	await flush()
}

test("the page registers the workspace service the jump needs", () => {
	const { definition, client } = module()
	assert.equal(definition.id, "agent-office-dsh-web")
	assert.equal(client.name, "agent-office-web")
	assert.deepEqual(Array.from(client.inject), ["uiWorkspace"])
	assert.equal(typeof client.apply, "function")
})

// A click leaves one Session for the page: it is revealed as a search result
// would be, and the empty answer after it must reveal nothing. The page asks
// again, because the next click arrives on a later request.
test("a click's Session is revealed and an empty answer opens nothing", async () => {
	const page1 = page([{ sessionId: "session-a" }, {}])
	await flush()
	assert.deepEqual(page1.opened, ["session-a"])
	assert.equal(page1.fetches[0].url, JUMP_URL)
	assert.equal(page1.fetches[0].init.cache, "no-store")
	assert.equal(page1.fetches[0].init.signal.aborted, false)
	assert.equal(page1.fetches.length, 2, "an answer reconnects at once")

	await fire(page1)
	assert.deepEqual(page1.opened, ["session-a"], "an empty answer opens nothing")
	assert.equal(page1.fetches.length, 3, "the page keeps asking")
})

// The Host may be restarting, or still be an older one that answers at once
// with nothing. Either way the page must ask again, or the next click opens
// nothing. It must not spin: a miss waits.
test("a failed request or a blank answer waits and asks again", async () => {
	const page1 = page([{ fails: true }, { sessionId: "" }, { sessionId: "session-b" }])
	await flush()
	assert.deepEqual(page1.opened, [])
	assert.equal(page1.fetches.length, 1)
	assert.equal(page1.timers.length, 1, "a failure waits instead of spinning")

	await fire(page1)
	assert.deepEqual(page1.opened, [])
	assert.equal(page1.fetches.length, 2, "a blank answer is not a Session")

	await fire(page1)
	assert.deepEqual(page1.opened, ["session-b"])
})

// A reload replaces the plugin: the old request must be aborted, or it would
// race the new page for the next click. A timer already armed must not ask
// again after the page is gone.
test("unloading the page stops the request it is holding", async () => {
	const hung = page([{ hang: true }])
	await flush()
	assert.equal(hung.fetches.length, 1)
	hung.unload()
	await flush()
	assert.equal(hung.fetches.length, 1, "an aborted request does not ask again")
	assert.deepEqual(hung.opened, [])
	assert.equal(hung.fetches[0].init.signal.aborted, true)

	const waiting = page([])
	await flush()
	const asked = waiting.fetches.length
	assert.ok(asked >= 1)
	assert.ok(waiting.timers.length >= 1)
	waiting.unload()
	await fire(waiting)
	assert.equal(waiting.fetches.length, asked, "no request after unload")
})
