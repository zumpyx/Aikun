// 接入文档(docs.js 迁移)
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Table, TBody, TD, TH, THead, TR } from '@/components/ui/table'
import { onPageMuted } from '@/lib/ui'

/** 正文段落:说明文字直接落在页面底色上,用比 muted-foreground 深一档的颜色。 */
const P = `mb-3 text-sm leading-relaxed ${onPageMuted}`

function CodeBlock({ children }: { children: string }) {
  return (
    <pre className="mb-3 overflow-x-auto rounded-md bg-muted p-3.5 text-sm leading-relaxed">
      <code className="text-slate-700">{children}</code>
    </pre>
  )
}

export default function Docs() {
  const baseUrl = window.location.origin
  return (
    <div className="space-y-4">
      <h2 className="text-xl font-bold">接口文档</h2>
      <p className={P}>
        接口地址: <code className="rounded bg-muted px-2 py-0.5 text-slate-700">{baseUrl}</code>
        — 使用 API 密钥调用,请求头携带 <code className="rounded bg-muted px-2 py-0.5 text-slate-700">Authorization: Bearer sk-...</code>(密钥在「密钥管理」页创建)
      </p>

      <Card>
        <CardHeader><CardTitle>AI 代理 — OpenAI 兼容接口</CardTitle></CardHeader>
        <CardContent className="space-y-2">
          <p className={P}>与 OpenAI API 格式兼容，可用任何 OpenAI SDK 直接调用，支持流式（<code className="text-slate-700">stream: true</code>）。</p>
          <p className={P}>路径里的 <code className="text-slate-700">/v1</code> 可带可不带;模型名不区分大小写。</p>
          <h3 className="pt-2 font-semibold">Chat Completions</h3>
          <CodeBlock>{`POST ${baseUrl}/v1/chat/completions
Authorization: Bearer sk-...
Content-Type: application/json

{
  "model": "gpt-4",
  "messages": [{"role": "user", "content": "Hello"}],
  "stream": false
}

→ 200
{
  "id": "chatcmpl-...",
  "object": "chat.completion",
  "choices": [{"message": {"role": "assistant", "content": "..."}}],
  "usage": {"prompt_tokens": 10, "completion_tokens": 20, "total_tokens": 30}
}`}</CodeBlock>
          <h3 className="pt-2 font-semibold">列出可用模型</h3>
          <CodeBlock>{`GET ${baseUrl}/v1/models
Authorization: Bearer sk-...

→ 200
{"object": "list", "data": [{"id": "gpt-4", "object": "model", "owned_by": "aikun"}]}`}</CodeBlock>
        </CardContent>
      </Card>

      <Card>
        <CardHeader><CardTitle>AI 代理 — OpenAI Responses 接口(codex 等客户端)</CardTitle></CardHeader>
        <CardContent>
          <p className={P}>
            与 OpenAI Responses API 格式兼容，codex 等使用 <code className="text-slate-700">/v1/responses</code> 的客户端可直接接入，支持流式。
          </p>
          <CodeBlock>{`POST ${baseUrl}/v1/responses
Authorization: Bearer sk-...
Content-Type: application/json

{
  "model": "gpt-5",
  "input": "Hello",
  "stream": true
}`}</CodeBlock>
        </CardContent>
      </Card>

      <Card>
        <CardHeader><CardTitle>AI 代理 — 通用端点透传</CardTitle></CardHeader>
        <CardContent>
          <p className={P}>
            以下 OpenAI 兼容端点原样转发到上游,不做协议转换。响应里带 usage 的(embeddings)按价格表计费,没有的(images / moderations)按 0 元记账。
          </p>
          <CodeBlock>{`POST ${baseUrl}/v1/embeddings
POST ${baseUrl}/v1/moderations
POST ${baseUrl}/v1/images/generations
POST ${baseUrl}/v1/rerank
Authorization: Bearer sk-...
Content-Type: application/json

{
  "model": "text-embedding-3-small",
  "input": "Hello"
}`}</CodeBlock>
        </CardContent>
      </Card>

      <Card>
        <CardHeader><CardTitle>AI 代理 — Anthropic 兼容接口</CardTitle></CardHeader>
        <CardContent>
          <p className={P}>与 Anthropic Messages API 格式兼容，可用 Anthropic SDK 调用（也接受 <code className="text-slate-700">x-api-key</code> 头代替 Bearer）。上游是哪种协议都可以,网关会自动转换（含流式、工具调用、图片）。</p>
          <h3 className="mb-2 font-semibold">Messages</h3>
          <CodeBlock>{`POST ${baseUrl}/v1/messages
x-api-key: sk-...
anthropic-version: 2023-06-01
Content-Type: application/json

{
  "model": "claude-sonnet-4-20250514",
  "max_tokens": 1024,
  "messages": [{"role": "user", "content": "Hello"}],
  "stream": false
}

→ 200
{
  "id": "msg_...",
  "type": "message",
  "role": "assistant",
  "content": [{"type": "text", "text": "..."}],
  "stop_reason": "end_turn",
  "usage": {"input_tokens": 10, "output_tokens": 20}
}`}</CodeBlock>
        </CardContent>
      </Card>

      <Card>
        <CardHeader><CardTitle>AI 代理 — MCP 工具透传(ZCode 渠道)</CardTitle></CardHeader>
        <CardContent>
          <p className={P}>
            ZCode 订阅自带的远程 MCP 工具(天眼查企业查询 <code className="text-slate-700">finance_tianyancha</code>、图片搜索 <code className="text-slate-700">image_search</code> 等)
            可直接经网关调用:鉴权用<b>你的网关 API Key</b>,消耗所选 ZCode 渠道的套餐额度,网关侧 0 元记账。目录查询与调用示例:
          </p>
          <CodeBlock>{`GET ${baseUrl}/v1/mcp
Authorization: Bearer sk-...
→ 200 {"servers": [{"key": "finance_tianyancha", "description": "天眼查企业信息查询(工商/股权/涉诉/舆情)"}, ...]}

POST ${baseUrl}/v1/mcp/finance_tianyancha
Authorization: Bearer sk-...
Mcp-Session-Id: <initialize 返回的会话 ID,后续请求携带>
Content-Type: application/json

{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "tools/call",
  "params": {"name": "search_companies", "arguments": {"query": "智谱"}}
}

→ 200(JSON-RPC 结果原样回传;initialize / tools/list 同理)}`}</CodeBlock>
          <p className={P}>只支持 POST;没有可用的 ZCode 渠道时返回 503。</p>
        </CardContent>
      </Card>

      <Card>
        <CardHeader><CardTitle>错误语义</CardTitle></CardHeader>
        <CardContent>
          <p className={P}>请求被入口拒绝时返回完整的 JSON 错误,格式与官方一致。</p>
          <Table>
            <THead><TR><TH>状态码</TH><TH>type</TH><TH>触发条件</TH></TR></THead>
            <TBody>
              <TR><TD>400</TD><TD><code className="text-slate-700">invalid_request_error</code></TD><TD>请求体缺少 model 字段等格式错误</TD></TR>
              <TR><TD>401</TD><TD><code className="text-slate-700">unauthorized</code></TD><TD>API Key 缺失、无效、已过期或被删除</TD></TR>
              <TR><TD>402</TD><TD><code className="text-slate-700">insufficient_quota</code></TD><TD>账户余额 ≤ 0,充值后自动恢复</TD></TR>
              <TR><TD>403</TD><TD><code className="text-slate-700">model_not_allowed</code></TD><TD>该 API Key 的模型白名单不含请求的模型</TD></TR>
              <TR><TD>429</TD><TD><code className="text-slate-700">rate_limit_error</code></TD><TD>触发 API Key 限额:每分钟请求数 / 每日 Token 额度 / 并发在途上限(均可在「密钥管理」页配置)</TD></TR>
              <TR><TD>502</TD><TD><code className="text-slate-700">upstream_error</code></TD><TD>所有可用渠道均失败(已达最大重试次数)</TD></TR>
              <TR><TD>503</TD><TD><code className="text-slate-700">provider_unavailable</code></TD><TD>没有任何已启用渠道声明支持该模型</TD></TR>
            </TBody>
          </Table>
        </CardContent>
      </Card>

      <Card>
        <CardHeader><CardTitle>钱包 — 兑换码充值</CardTitle></CardHeader>
        <CardContent>
          <p className={P}>
            兑换码由管理员发放。同一用户 10 分钟内连续兑换失败 5 次将被限流(429);
            无效、已使用、已过期的码统一返回 <code className="text-slate-700">invalid_code</code>(400),不区分原因。
          </p>
          <CodeBlock>{`POST ${baseUrl}/api/users/me/redemptions
Authorization: Bearer <登录会话令牌>(API Key 不适用)
Content-Type: application/json

{"code": "AK-XXXX-XXXX-XXXX-XXXX"}

→ 201
{"amount": 10.0, "balance": 25.5}`}</CodeBlock>
        </CardContent>
      </Card>
    </div>
  )
}
