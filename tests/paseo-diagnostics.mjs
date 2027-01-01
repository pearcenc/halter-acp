// Verify failure details through the installed Paseo ACP client, without a daemon.
import assert from 'node:assert/strict'
import { createServer } from 'node:http'
import { mkdtempSync, mkdirSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { resolve } from 'node:path'
import { once } from 'node:events'

const { GenericACPAgentClient } = await import(process.argv[2])
const dir = mkdtempSync(tmpdir() + '/halter-paseo-diagnostics-')
const cwd = dir + '/workspace'
mkdirSync(cwd)
const timers = new Set()
let requests = 0
const server = createServer(async (req, res) => {
  let data = ''
  for await (const part of req) data += part
  JSON.parse(data)
  requests += 1
  res.writeHead(200, {'Content-Type':'text/event-stream'})
  const response = {id:'resp_'+requests,created_at:0,model:'fixture',object:'response',output:[]}
  const events = [
    {type:'response.created',response:{...response,status:'in_progress'}},
    {type:'response.output_text.delta',item_id:'msg_1',content_index:0,output_index:0,delta:'partial',logprobs:[]},
  ]
  events.forEach((e,sequence_number)=>res.write('data: '+JSON.stringify({...e,sequence_number})+'\n\n'))
  const timer = setTimeout(() => { timers.delete(timer); res.end() }, 1400)
  timers.add(timer)
})
server.listen(0, '127.0.0.1')
await once(server, 'listening')
const logger = {child(){return this},debug(){},info(){},warn(){},error(){},trace(){}}
const client = new GenericACPAgentClient({
  providerId:'halter', logger, command:[resolve(process.argv[3] || 'target/debug/halter-acp')],
  env:{
    HALTER_ACP_STATE:dir+'/state', OMLX_MODEL:'fixture', OMLX_API_KEY:'dummy',
    OMLX_STREAM_IDLE_SECS:'1', HALTER_ACP_TOOL_MODE:'coding',
    HALTER_ACP_COMPACTION_THRESHOLD:'209715',
    OMLX_BASE_URL:'http://127.0.0.1:'+server.address().port+'/v1/',
    OMLX_EXTRA_BODY:'{}',
  }
})
let session
try {
  session = await client.createSession({provider:'acp',cwd,providerOptions:{supportsMcpServers:false}})
  const failures = []
  session.subscribe(event => { if (event.type === 'turn_failed') failures.push(event) })
  for (let index = 0; index < 2; index += 1) {
    await session.run('stall').catch(() => {})
    assert.equal(failures.length,index+1)
    const failure = failures[index]
    assert.match(failure.error,/Provider stream stayed idle beyond its timeout \(1s\)/)
    assert.equal(failure.code,'-32603')
    assert.match(failure.diagnostic,/omlx:stream:stream_idle_timeout:1s/)
    assert.match(failure.diagnostic,/"retryable":true/)
    assert.match(failure.diagnostic,/"automaticRetry":false/)
  }
  assert.equal(requests,2)
  console.log('Paseo preserved sanitized timeout messages and diagnostic fingerprints')
} finally {
  await session?.close()
  for (const timer of timers) clearTimeout(timer)
  server.closeAllConnections()
  server.close()
  rmSync(dir,{recursive:true,force:true})
}
