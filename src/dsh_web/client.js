// @agent-office-dsh-web browser half — written by `agent-office connect dsh`.
// Plain script in DSH's client module format (no build step).
//
// A click in agent-office names the Session to show. DSH has no deep link to
// one, and the Host cannot switch this page's view, so the office leaves the
// id for its Host and this page holds a request open for it. A timer would be
// clamped while the tab sits in the background, and the click would expire
// before the page asked. The Host answers the open request, and
// `uiWorkspace.openSession` reveals it as a search result would.
window.__ModuleLoader__.load({
	id: "agent-office-dsh-web",
	factory: () => {
		var module = { exports: {} };
		const inject = ["uiWorkspace"];
		const JUMP_URL = "/api/agent-office/jump";
		// An older Host answers at once with nothing. Waiting keeps that from
		// spinning a core; a held request lasts far longer than this, so a
		// real answer reconnects immediately.
		const QUICK_MS = 500;
		const RETRY_MS = 1000;
		function apply(ctx) {
			let disposed = false;
			let inflight = null;
			ctx.effect(() => () => {
				disposed = true;
				if (inflight) inflight.abort();
			});
			// One request at a time: the Host consumes each answer, and two
			// requests in flight would race this page for the next click.
			const loop = async () => {
				while (!disposed) {
					const controller = new AbortController();
					inflight = controller;
					const started = Date.now();
					let sessionId;
					let failed = false;
					try {
						const response = await fetch(JUMP_URL, {
							cache: "no-store",
							headers: { accept: "application/json" },
							signal: controller.signal,
						});
						if (response.ok) {
							const jump = await response.json();
							if (jump && typeof jump.sessionId === "string" && jump.sessionId) {
								sessionId = jump.sessionId;
							}
						}
					} catch {
						failed = true;
					}
					if (disposed) return;
					if (sessionId !== undefined) {
						try {
							ctx.uiWorkspace.openSession(sessionId);
						} catch {}
					}
					if (failed || (sessionId === undefined && Date.now() - started < QUICK_MS)) {
						await new Promise((resolve) => setTimeout(resolve, RETRY_MS));
					}
				}
			};
			loop();
		}
		module.exports.name = "agent-office-web";
		module.exports.inject = inject;
		module.exports.apply = apply;
		return module.exports;
	},
});
