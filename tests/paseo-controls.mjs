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
let inputTokens = 12000
const server = createServer(async (req, res) => {
  let data = ''
  for await (const part of req) data += part
  requests.push({path:req.url,body:JSON.parse(data)})
  res.writeHead(200, {'Content-Type':'text/event-stream'})
  const response = {id:'resp_'+Date.now(),created_at:0,model:'fixture',object:'response',output:[]}
  const events = [
    {type:'response.created',response:{...response,status:'in_progress'}},
    {type:'response.output_text.delta',item_id:'msg_1',content_index:0,output_index:0,delta:'ok',logprobs:[]},
    {type:'response.completed',response:{...response,status:'completed',usage:{
      input_tokens:inputTokens, input_tokens_details:{cached_tokens:1000},
      output_tokens:24, output_tokens_details:{reasoning_tokens:8}, total_tokens:inputTokens+24
    }}}
  ]
  events.forEach((e,sequence_number)=>res.write('data: '+JSON.stringify({...e,sequence_number})+'\n\n'))
  res.end()
})
server.listen(0, '127.0.0.1')
await once(server, 'listening')
const logger = {child(){return this},debug(){},info(){},warn(){},error(){},trace(){}}
const client = new GenericACPAgentClient({
  providerId:'halter', logger, command:[resolve(process.argv[3] || 'target/debug/halter-acp')],
  env:{
    HALTER_ACP_STATE:dir+'/state', OMLX_MODEL:'fixture', OMLX_API_KEY:'dummy',
    OMLX_BASE_URL:'http://127.0.0.1:'+server.address().port+'/v1/',
    OMLX_EXTRA_BODY:JSON.stringify({chat_template_kwargs:{reasoning_effort:'max',flag:true},
      thinking_budget:123,max_tokens:456,max_output_tokens:789,temperature:0.2})
  }
})
let session
try {
  session = await client.createSession({provider:'acp',cwd,providerOptions:{supportsMcpServers:false}})
  const usage = []
  session.subscribe(event => {
    if (event.type === 'usage_updated') usage.push(event.usage)
  })
  async function check(effort, budget, cap) {
    usage.length = 0
    const result = await session.run('test')
    assert.equal(result.finalText,'ok')
    assert.equal(usage.at(-1)?.contextWindowMaxTokens,262144)
    assert.equal(usage.at(-1)?.contextWindowUsedTokens,inputTokens+24)
    inputTokens += 100
    const {body,path} = requests.shift()
    assert.equal(path,'/v1/responses')
    assert.equal(body.model,'fixture')
    assert.equal(body.stream,true)
    assert.equal(body.reasoning.effort,effort)
    assert.equal(body.max_output_tokens,cap)
    assert.equal(body.thinking_budget,budget)
    assert.equal(body.max_tokens,undefined)
    assert.equal(body.temperature,0.2)
    assert.deepEqual(body.chat_template_kwargs,{flag:true})
    assert.equal(body.messages,undefined)
    console.log('Verified', path, effort, budget, cap)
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
