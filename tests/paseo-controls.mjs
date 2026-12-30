// Exercise the installed Paseo client with a loopback oMLX stand-in.
import assert from 'node:assert/strict'
import { createServer } from 'node:http'
import { mkdtempSync, mkdirSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { resolve } from 'node:path'
import { once } from 'node:events'

const { GenericACPAgentClient } = await import(process.argv[2])
const dir = mkdtempSync(tmpdir() + '/halter-paseo-')
const cwd = dir + '/workspace'
mkdirSync(cwd)
const requests = []
const server = createServer(async (req, res) => {
  let data = ''
  for await (const part of req) data += part
  requests.push(JSON.parse(data))
  res.writeHead(200, {'Content-Type':'text/event-stream'})
  res.end('data: {"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n')
})
server.listen(0, '127.0.0.1')
await once(server, 'listening')
const logger = {child(){return this},debug(){},info(){},warn(){},error(){},trace(){}}
const client = new GenericACPAgentClient({
  providerId:'halter', logger, command:[resolve(process.argv[3] || 'target/debug/halter-acp')],
  env:{
    HALTER_ACP_STATE:dir+'/state', OMLX_MODEL:'fixture', OMLX_API_KEY:'dummy',
    OMLX_BASE_URL:'http://127.0.0.1:'+server.address().port+'/v1',
    OMLX_EXTRA_BODY:JSON.stringify({chat_template_kwargs:{reasoning_effort:'max',flag:true},thinking_budget:123,max_tokens:456,temperature:0.2})
  }
})
let session
try {
  session = await client.createSession({provider:'acp',cwd,providerOptions:{supportsMcpServers:false}})
  async function check(effort, budget, cap) {
    await session.run('test')
    const body = requests.shift()
    assert.equal(body.model,'fixture')
    assert.equal(body.temperature,0.2)
    assert.equal(body.chat_template_kwargs.flag,true)
    assert.equal(body.chat_template_kwargs.reasoning_effort,effort)
    assert.equal(body.thinking_budget,budget)
    assert.equal(body.max_tokens,cap)
    console.log('Verified', effort, budget, cap)
  }
  await check('high',2048,8192)
  for (const [id, effort, budget, cap] of [
    ['fast','low',512,4096],
    ['deep','max',4096,12288],
    ['extended','max',8192,16384],
    ['balanced','high',2048,8192]
  ]) {
    await session.setThinkingOption(id)
    await check(effort, budget, cap)
  }
} finally {
  await session?.close()
  server.close()
  rmSync(dir,{recursive:true,force:true})
}
