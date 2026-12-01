import assert from "node:assert/strict"
import { createServer } from "node:http"
import { mkdtempSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { test } from "node:test"
import * as oauth from "../../third_party/magpie-aws-quick-bridge/plugin/oauth.mjs"
import * as store from "../../third_party/magpie-aws-quick-bridge/gateway/store.mjs"
import { poolReady } from "./pool-policy.mjs"

const fake = (endpoint) => ({ type: "oauth", access: "fake-access", refresh: "fake-refresh", clientId: "fake-client", tokenEndpoint: endpoint, expires: Date.now() - 1000 })

test("refused refresh persists as login required, is skipped by the pool and clears on sign-in", async () => {
  let calls = 0
  const server = createServer((req, res) => {
    calls++
    res.writeHead(403, { "content-type": "application/json" })
    res.end(JSON.stringify({ Message: "User: anonymous is not authorized to perform: sso-oauth:CreateTokenWithIAM" }))
  })
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve))
  const dir = mkdtempSync(join(tmpdir(), "quick-expired-"))
  try {
    const auth = fake(`http://127.0.0.1:${server.address().port}/token`)
    store.saveAccount(auth, dir)
    const account = new store.Account(dir)
    const entry = { account, port: 4401, rest: 0 }
    assert.equal(poolReady(entry, Date.now(), new Set()), true)
    await assert.rejects(account.get(), { signIn: "expired" })
    assert.equal(account.needsSignIn(), true)
    assert.equal(new store.Account(dir).needsSignIn(), true)
    assert.equal(poolReady(entry, Date.now(), new Set()), false)
    await assert.rejects(account.get(), { signIn: "expired" })
    await assert.rejects(account.renew(), { signIn: "expired" })
    assert.equal(calls, 1)
    store.saveAccount({ ...auth, access: "fake-new-access", expires: Date.now() + 3600000 }, dir)
    assert.equal(account.needsSignIn(), false)
    assert.equal(poolReady(entry, Date.now(), new Set()), true)
  } finally {
    server.close()
    rmSync(dir, { recursive: true, force: true })
  }
})

test("403 is expired, but 400 unrelated errors, 5xx and network failures are not", async () => {
  let status = 403
  let body = "AccessDenied"
  const server = createServer((req, res) => { res.writeHead(status); res.end(body) })
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve))
  const endpoint = `http://127.0.0.1:${server.address().port}/token`
  try {
    for (body of ["AccessDenied", "UnauthorizedClient", "not authorized"]) {
      await assert.rejects(oauth.refresh(fake(endpoint)), { signIn: "expired" })
    }
    status = 400; body = "invalid_grant"
    await assert.rejects(oauth.refresh(fake(endpoint)), { signIn: "expired" })
    for (const code of [400, 500, 503]) {
      status = code; body = "temporary failure"
      await assert.rejects(oauth.refresh(fake(endpoint)), (e) => e.signIn !== "expired" && e.status === code)
    }
  } finally { await new Promise((resolve) => server.close(resolve)) }
  await assert.rejects(oauth.refresh(fake(endpoint)), (e) => e.signIn !== "expired")
})
import { spawn, execFileSync } from "node:child_process"
import { mkdirSync, writeFileSync } from "node:fs"
import { createServer as createNetServer } from "node:net"
import { fileURLToPath } from "node:url"

async function unusedPort() {
  const server = createNetServer()
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve))
  const port = server.address().port
  await new Promise((resolve) => server.close(resolve))
  return port
}

test("multi pool and status expose an expired account and restore it after sign-in", { timeout: 15000 }, async () => {
  let calls = 0
  const upstream = createServer((req, res) => { calls++; res.writeHead(403); res.end("not authorized") })
  await new Promise((resolve) => upstream.listen(0, "127.0.0.1", resolve))
  const root = mkdtempSync(join(tmpdir(), "quick-pool-"))
  const accounts = join(root, "accounts")
  const home = join(accounts, "one")
  mkdirSync(home, { recursive: true })
  const port = await unusedPort()
  const poolPort = await unusedPort()
  const endpoint = `http://127.0.0.1:${upstream.address().port}/token`
  const auth = fake(endpoint)
  store.saveAccount(auth, home)
  writeFileSync(join(home, "cle.json"), JSON.stringify({ port }))
  writeFileSync(join(home, "config.json"), JSON.stringify({ apiKey: "fake-account-key" }))
  writeFileSync(join(root, "pool.json"), JSON.stringify({ port: poolPort, apiKey: "fake-pool-key" }))
  const script = fileURLToPath(new URL("./entry.mjs", import.meta.url))
  const child = spawn(process.execPath, [script, "multi", "--worker", "yes", "--accounts", accounts], { stdio: ["pipe", "pipe", "ignore"] })
  try {
    await new Promise((resolve, reject) => {
      let text = ""
      child.stdout.on("data", (chunk) => { text += chunk; if (text.includes('"event":"multi"')) resolve() })
      child.once("exit", (code) => reject(new Error(`multi exited: ${code}`)))
    })
    const base = `http://127.0.0.1:${poolPort}`
    const headers = { "x-api-key": "fake-pool-key", "content-type": "application/json" }
    const turn = () => fetch(base + "/v1/messages", { method: "POST", headers, body: JSON.stringify({ model: "smart", messages: [{ role: "user", content: "hello" }] }) })
    assert.equal((await turn()).status, 401)
    const status = await (await fetch(base + "/pool/status", { headers })).json()
    assert.equal(status.accounts[0].expired, true)
    assert.equal((await turn()).status, 529)
    assert.equal(calls, 1)
    const cli = JSON.parse(execFileSync(process.execPath, [script, "status", "--home", home], { encoding: "utf8" }))
    assert.equal(cli.expired, true)
    store.saveAccount({ ...auth, access: "fake-signed-in-again" }, home)
    assert.equal((await turn()).status, 401)
    assert.equal(calls, 2)
  } finally {
    child.kill()
    await new Promise((resolve) => child.once("exit", resolve))
    await new Promise((resolve) => upstream.close(resolve))
    rmSync(root, { recursive: true, force: true })
  }
})
