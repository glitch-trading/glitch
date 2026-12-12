const assert = require("node:assert/strict")
const { chromium } = require("playwright-core")

async function smoke() {
	const browser = await chromium.launch()
	try {
		const page = await browser.newPage({
			ignoreHTTPSErrors: true,
			extraHTTPHeaders: { "X-Glitch-Proxy-Token": "client-supplied-value" },
		})
		page.on("pageerror", error => console.error("Dashboard error:", error.message))
		page.on("requestfailed", request => console.error("Request failed:", request.url(), request.failure()?.errorText))
		page.on("response", response => {
			if (!response.ok()) console.error("HTTP", response.status(), response.url())
		})
		const feeds = "https://glitch.test"
		const lab = "https://lab.test"
		const studies = await page.request.get(`${lab}/api/lab/studies`, {
			headers: { "X-Glitch-Proxy-Token": "client-supplied-value" },
			timeout: 5000,
		})
		assert.equal(studies.status(), 200)
		assert.match(studies.headers()["content-type"], /^application\/json\b/)
		assert.deepEqual((await studies.json()).runs, [])
		console.log("Lab proxy returned the empty study registry")

		const catalog = page.waitForResponse(`${feeds}/api/markets`, { timeout: 15000 })
		const script = page.waitForResponse(
			response => response.url().startsWith(`${feeds}/assets/`) && response.request().resourceType() === "script",
			{ timeout: 15000 },
		)
		const stylesheet = page.waitForResponse(
			response => response.url().startsWith(`${feeds}/assets/`) && response.request().resourceType() === "stylesheet",
			{ timeout: 15000 },
		)
		const [markets, js, css, dashboard] = await Promise.all([
			catalog, script, stylesheet, page.goto(`${feeds}/markets`, { timeout: 15000 }),
		])
		assert.equal(dashboard.status(), 200)
		assert.equal(js.status(), 200)
		assert.match(js.headers()["content-type"], /javascript/)
		assert.equal(css.status(), 200)
		assert.match(css.headers()["content-type"], /^text\/css\b/)
		assert.equal(markets.request().method(), "GET")
		assert.equal(markets.status(), 200)
		const { status, markets: pairs } = await markets.json()
		assert.equal(status, "not_supported")
		assert.ok(pairs.some(pair => pair.pair === "xyz-GOLD-USD" && pair.class === "rwa"))
		await page.getByText("GOLD/USD", { exact: true }).waitFor({ timeout: 5000 })
		console.log("Feeds proxy served dashboard assets and rendered a built-in archive market")
	} finally {
		await browser.close()
	}
}

smoke().catch(error => {
	console.error(error)
	process.exitCode = 1
})
