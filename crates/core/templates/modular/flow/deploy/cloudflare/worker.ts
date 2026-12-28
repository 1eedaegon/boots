import { DurableObject } from 'cloudflare:workers'

const PORT = 8080
/** 1/4 vCPU and 1 GiB; `standard-1` and on have more. */
const SIZE = 'basic'
/** How long the server runs on after the last request. */
const RUNS_ON_MS = 10 * 60_000
/** How often it is asked whether it is up, and how many times. */
const LOOK_AGAIN_MS = 200
const LOOKS = 100
/** How long a server with another image or other secrets has to finish what it does. It takes up to 10 seconds. */
const LAST_WORDS_MS = 15_000
const SIGTERM = 15

interface Env {
  SERVER: DurableObjectNamespace<Server>
  /** The secrets, which the server gets as its environment. */
  [setting: string]: unknown
}

/** Tells one setup from another without telling what is in it. */
async function fingerprint(setup: unknown): Promise<string> {
  const digest = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(JSON.stringify(setup)))
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, '0')).join('')
}

/** The container the server runs in. */
export class Server extends DurableObject<Env> {
  private up = false
  private starting?: Promise<void>

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env)
    const container = ctx.container
    // This object may be made anew while its container runs.
    if (container?.running) void ctx.blockConcurrencyWhile(() => container.setInactivityTimeout(RUNS_ON_MS))
  }

  async fetch(request: Request): Promise<Response> {
    this.starting ??= this.start().finally(() => {
      this.starting = undefined
    })
    await this.starting
    const url = new URL(request.url)
    url.protocol = 'http:'
    url.host = 'server'
    const forwarded = new Request(url, request)
    forwarded.headers.delete('host')
    return this.container().getTcpPort(PORT).fetch(forwarded)
  }

  private container(): Container {
    if (!this.ctx.container) throw new Error('wrangler.jsonc names no container for this class')
    return this.ctx.container
  }

  /** Stops a server that was started with another `setup`. */
  private async stopOutdated(container: Container, setup: string): Promise<void> {
    if (!container.running) return
    const info = await container.inspect()
    // Without an image it is only just starting.
    if (!info?.image || info.labels.setup === setup) return
    container.signal(SIGTERM)
    const stopped = container.monitor().catch((error: unknown) => console.error('the old server stopped:', error))
    await Promise.race([stopped, scheduler.wait(LAST_WORDS_MS)])
    if (container.running) await container.destroy()
  }

  /** Starts the server if it does not run, and waits until it answers. */
  private async start(): Promise<void> {
    const container = this.container()
    if (container.running && this.up) return
    this.up = false
    // A deployment or a new secret makes this object anew, so it is asked here once for each.
    const image = container.images.base
    const settings = Object.entries(this.env).filter((entry): entry is [string, string] => typeof entry[1] === 'string')
    const setup = await fingerprint([image, ...settings.sort(([one], [other]) => (one < other ? -1 : 1))])
    await this.stopOutdated(container, setup)
    if (!container.running) {
      const env = Object.fromEntries(settings)
      container.start({ image, instance: SIZE, enableInternet: true, env, labels: { setup } })
      this.ctx.waitUntil(container.monitor().catch((error: unknown) => console.error('the server stopped:', error)))
      await container.setInactivityTimeout(RUNS_ON_MS)
    }
    for (let look = 0; look < LOOKS; look++) {
      try {
        const health = await container.getTcpPort(PORT).fetch('http://server/health', { signal: AbortSignal.timeout(1000) })
        await health.body?.cancel()
        if (health.ok) {
          this.up = true
          return
        }
      } catch {
        // It does not listen yet.
      }
      await scheduler.wait(LOOK_AGAIN_MS)
    }
    throw new Error('the server did not start; its log says why')
  }
}

export default {
  fetch: (request, env) => env.SERVER.getByName('server').fetch(request),
  scheduled: async (_event, env) => {
    await env.SERVER.getByName('server').fetch('http://server/health')
  },
} satisfies ExportedHandler<Env>
