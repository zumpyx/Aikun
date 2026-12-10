// 渠道页的类型注册表:内置应用(ZCode 国内 / MiniMax Code 国内 / Kimi Code 国内 /
// Grok Build / DeepSeek)各自一个配置点,其余渠道走通用表单。全部是前端定义——
// 服务端没有预设概念,建渠道时这里定死的协议 / 地址 / 备注原样落库。
import type { ProviderDetail } from './types'

/** 在线登录走的接口:/api/providers/<前缀>/login-init 与 login-poll。 */
export type OnlineLoginFlow = 'zcode' | 'minimax' | 'grok' | 'kimi' | 'workbuddy' | 'qoder'

export interface BuiltinDef {
  /** 分区 id,同时是类型选择卡片的主键 */
  id: string
  /** 落库 channel_kind */
  kind: string
  /** 区块标题 */
  label: string
  desc: string
  /** 建渠道时的名称(批量时服务端追加 -01、-02…) */
  name: string
  website_url: string
  docs_url: string
  protocols: string[]
  default_protocol: string
  openai_base_url: string
  anthropic_base_url: string
  keyPlaceholder: string
  hint: string
  /** 建渠道时写入的备注。ZCode / MiniMax 的 [国内] 前缀是网关识别国内账号的
   * 依据(看 note、website_url、base 里的 bigmodel / minimax.cn),不能丢。 */
  note?: string
  /** 模型留空时的兜底 */
  defaultModels?: string[]
  /** 余额查询地址 */
  balance_url?: string
  /** 凭证逐行粘贴、每个凭证建一个渠道 */
  batchKeys?: boolean
  onlineLogin?: OnlineLoginFlow
  /** 区块工具栏的「领取闲时额度」:对区块内全部订阅渠道逐个领取 */
  claimAll?: boolean
  /** 新建时的出网代理初值;不设 = 直连。目前只有 Grok Build 带默认代理。 */
  defaultProxy?: string
  /** 该类型一律直连:出网代理选了也会被网关忽略(表单里只作提示)。 */
  proxyIgnored?: boolean
  /** 「添加渠道」卡片上的凭证叫法,如「客户端 JWT」「access token」「refresh token」。 */
  credentialLabel?: string
  /** 在线登录弹窗里该类型自己的提醒(订阅门槛、凭证不要与官方 CLI 共用等)。 */
  loginNote?: string
}

export const ZCODE_CN: BuiltinDef = {
  id: 'zcode-cn',
  kind: 'zcode',
  label: 'ZCode（国内）',
  desc: 'GLM Coding Plan·国内(智谱 BigModel)订阅:在线登录或粘贴客户端 JWT;支持闲时额度领取',
  name: 'ZCode 订阅·国内',
  website_url: 'https://bigmodel.cn',
  docs_url: 'https://bigmodel.cn/glm-coding',
  protocols: ['anthropic'],
  default_protocol: 'anthropic',
  openai_base_url: 'https://zcode.z.ai',
  anthropic_base_url: 'https://zcode.z.ai',
  keyPlaceholder: 'ZCode 客户端 JWT(智谱 BigModel 国内账号),每行一个',
  hint: '国内版客户端(「连接 BigModel」登录)复制 JWT;推荐改用「在线登录」一键授权。API 同样走 zcode.z.ai(实测国内域 API 不可用),凭证与国际 z.ai 互不通用。',
  note: '[国内] 手动添加',
  batchKeys: true,
  onlineLogin: 'zcode',
  credentialLabel: '客户端 JWT',
  claimAll: true,
}

export const MINIMAX_CN: BuiltinDef = {
  id: 'minimax-code-cn',
  kind: 'minimax-code',
  label: 'MiniMax Code（国内）',
  desc: 'MiniMax Code·国内订阅:在线登录或粘贴 OAuth refresh token,凭据自动续期',
  name: 'CN-MiniMax-Code',
  website_url: 'https://agent.minimax.cn',
  docs_url: 'https://github.com/MiniMax-AI/minimax-code',
  protocols: ['anthropic'],
  default_protocol: 'anthropic',
  openai_base_url: 'https://agent.minimax.cn/mavis/api/v1/llm/v1',
  anthropic_base_url: 'https://agent.minimax.cn/mavis/api/v1/llm/v1',
  keyPlaceholder: 'MiniMax Code 的 OAuth refresh token,每行一个',
  hint: '国内官方端点 agent.minimax.cn。网关用 refresh token 自动换取并续期 access token(只填 access token 会过期);协议选 Anthropic。',
  note: '[国内] 手动添加',
  defaultModels: ['MiniMax-M3', 'MiniMax-M3.1-Flash', 'MiniMax-M2.7', 'MiniMax-M2.7-highspeed'],
  batchKeys: true,
  onlineLogin: 'minimax',
  credentialLabel: 'OAuth refresh token',
}

export const KIMI_CN: BuiltinDef = {
  id: 'kimi-code-cn',
  kind: 'kimi-code',
  label: 'Kimi Code（国内）',
  desc: 'Kimi Code·国内订阅:在线登录或粘贴 OAuth refresh token;一律直连',
  name: 'Kimi Code 订阅·国内',
  website_url: 'https://www.kimi.com/code',
  docs_url: 'https://www.kimi.com/code/docs/en/index.html',
  protocols: ['anthropic', 'openai'],
  default_protocol: 'anthropic',
  openai_base_url: 'https://api.kimi.com/coding/v1',
  anthropic_base_url: 'https://api.kimi.com/coding/v1',
  keyPlaceholder: 'Kimi Code 的 OAuth refresh token,每行一个',
  hint: '国内站 api.kimi.com,一律直连(不读环境变量代理,选了代理也会被忽略)。API Key 填 OAuth refresh token,access token 由网关自动换发;协议默认 Anthropic(也支持 OpenAI)。凭证不要与官方 Kimi Code CLI 共用——refresh token 单次轮换,共用会互踢。',
  // [国内] 前缀是网关判定国内账号的依据之一(与 isCnKimi 同口径),不能丢。
  note: '[国内] 手动添加',
  defaultModels: ['kimi-for-coding', 'k3', 'k3-256k', 'k3.1-pro', 'kimi-for-coding-highspeed', 'k3.1-pro-highspeed'],
  batchKeys: true,
  onlineLogin: 'kimi',
  proxyIgnored: true,
  credentialLabel: 'OAuth refresh token',
  loginNote: '在打开的 kimi.com 页面用国内账号授权;登录与之后的上游请求一律直连。凭证不要与官方 Kimi Code CLI 共用(refresh token 轮换会互踢)。',
}

export const GROK_BUILD: BuiltinDef = {
  id: 'grok-build',
  kind: 'grok-build',
  label: 'Grok Build',
  desc: 'xAI Grok Build·订阅渠道:在线登录或粘贴 OAuth refresh token;默认经 7897 代理出网',
  name: 'Grok Build 订阅',
  website_url: 'https://grok.com',
  docs_url: 'https://github.com/xai-org/grok-build',
  protocols: ['openai', 'anthropic', 'responses'],
  default_protocol: 'openai',
  openai_base_url: 'https://cli-chat-proxy.grok.com/v1',
  anthropic_base_url: 'https://cli-chat-proxy.grok.com/v1',
  keyPlaceholder: 'Grok Build 的 OAuth refresh token,每行一个',
  hint: '需 SuperGrok 或 X Premium+ 订阅。上游 cli-chat-proxy.grok.com,OpenAI / Anthropic / Responses 三种协议都支持;API Key 填 OAuth refresh token,access token 由网关自动换发。登录与上游请求默认走出网代理。凭证不要与官方 Grok CLI 共用——refresh token 每次刷新都轮换,共用会互踢。',
  // 模型留空时的兜底:与适配器 GrokBuildAdapter 的 DEFAULT_MODELS 保持一致(后端拉不到
  // 目录时用的也是这份);建好后在「详情」里点「获取模型」会被上游真实目录覆盖。
  defaultModels: ['grok-4.6', 'grok-4.5', 'grok-4', 'grok-4.3', 'grok-3', 'grok-composer-2.5-fast'],
  batchKeys: true,
  onlineLogin: 'grok',
  defaultProxy: 'http://127.0.0.1:7897',
  credentialLabel: 'OAuth refresh token',
  loginNote: '需 SuperGrok 或 X Premium+ 订阅;在打开的 x.ai 页面授权。凭证不要与官方 Grok CLI 共用(refresh token 轮换会互踢)。',
}

export const WORKBUDDY_CN: BuiltinDef = {
  id: 'workbuddy',
  kind: 'workbuddy',
  label: 'WorkBuddy（国内）',
  desc: '腾讯 WorkBuddy / CodeBuddy：在线登录；个人号签到、连登、猫猫旅行',
  name: 'WorkBuddy 订阅·国内',
  website_url: 'https://www.workbuddy.cn',
  docs_url: 'https://www.workbuddy.cn',
  protocols: ['openai'],
  default_protocol: 'openai',
  openai_base_url: 'https://www.workbuddy.cn',
  anthropic_base_url: '',
  keyPlaceholder: 'WorkBuddy refresh token，每行一个',
  hint: '只接国内站 www.workbuddy.cn。推荐在线登录。手填时 API Key 填 refresh token，不要填 access token。企业号和静态 Key 可以对话，但没有个人活动。',
  note: '[国内] 手动添加',
  defaultModels: ['deepseek-v4.1-flash', 'glm-5.3', 'glm-5.2', 'kimi-k3', 'hy4-preview', 'minimax-m3'],
  batchKeys: true,
  onlineLogin: 'workbuddy',
  credentialLabel: 'refresh token',
  loginNote: '在打开的腾讯页面用国内账号授权。授权成功后渠道保存 refresh token，access token 由网关续期。',
}

export const QODER_CN: BuiltinDef = {
  id: 'qoder',
  kind: 'qoder',
  label: 'Qoder（国内）',
  desc: 'Qoder 国内订阅：在线登录或粘贴 drt- / pt-；只领取已可领的活动',
  name: 'Qoder 订阅·国内',
  website_url: 'https://qoder.com.cn',
  docs_url: 'https://qoder.com.cn',
  protocols: ['openai'],
  default_protocol: 'openai',
  openai_base_url: 'https://gateway.qoder.com.cn',
  anthropic_base_url: '',
  keyPlaceholder: 'drt- 开头的 refresh token，或 pt- 个人令牌，每行一个',
  hint: '只接国内站 qoder.com.cn。推荐在线登录。手填 drt- refresh token 或 pt- 个人令牌。网关不代做桌面任务，只领取已经可领的积分、兑换码和 Pro 包。',
  note: '[国内] 手动添加',
  defaultModels: ['Qwen3.8-Max', 'Qwen3.7-Max', 'DeepSeek-V4-Pro', 'GLM-5.3', 'Kimi-K3', 'Auto'],
  batchKeys: true,
  onlineLogin: 'qoder',
  credentialLabel: 'refresh token 或 PAT',
  loginNote: '在打开的 qoder.com.cn 页面授权。国际站 qoder.com 不能用这个入口。',
}

export const DEEPSEEK: BuiltinDef = {
  id: 'deepseek',
  kind: 'deepseek',
  label: 'DeepSeek',
  desc: 'DeepSeek 官方:填 API Key,模型列表与余额自动从官方获取',
  name: 'DeepSeek',
  website_url: 'https://platform.deepseek.com',
  docs_url: 'https://api-docs.deepseek.com/zh-cn/',
  protocols: ['openai'],
  default_protocol: 'openai',
  openai_base_url: 'https://api.deepseek.com',
  anthropic_base_url: '',
  keyPlaceholder: 'DeepSeek API Key',
  hint: '对话与模型列表都走 https://api.deepseek.com(不带 /v1),协议和地址由适配器决定。',
  balance_url: 'https://api.deepseek.com/user/balance',
}

/** 已支持的内置应用:每个一页区块,顺序即页面顺序。 */
export const BUILTINS: readonly BuiltinDef[] = [ZCODE_CN, MINIMAX_CN, KIMI_CN, WORKBUDDY_CN, QODER_CN, GROK_BUILD, DEEPSEEK]

/** 凭证由网关托管的订阅类型:渠道 api_key 存的是 OAuth refresh token,access token
 * 由网关按需换发。refresh token 每次换发都轮换——表单里不能拿用户粘贴的那份去
 * 换发(换完粘贴的这份就作废、新值又没处落库,渠道一建好就是死凭证)。所以这几类
 * 在表单里不拉模型,用内置默认目录建渠道;建好后在「详情」里带 provider_id 拉取
 * (那一步由网关换发并把轮换后的新值写回渠道)。 */
export const OAUTH_MANAGED_KINDS: readonly string[] = ['grok-build', 'kimi-code', 'minimax-code', 'workbuddy', 'qoder']
export const isOAuthManaged = (kind?: string | null) => OAUTH_MANAGED_KINDS.includes((kind ?? '').trim())

/** 待接入的内置应用。国内 WorkBuddy / Qoder 已开放，这里先留空。 */
export const COMING_SOON: readonly { id: string; label: string; hint: string }[] = []

/** 通用表单的常用地址:点一下填好协议 / Base URL / 名称,字段仍可改。 */
export interface QuickFill {
  id: string
  name: string
  website_url: string
  docs_url: string
  protocol: string
  base_url: string
}

export const QUICK_FILLS: readonly QuickFill[] = [
  {
    id: 'glm', name: '智谱 GLM', website_url: 'https://bigmodel.cn',
    docs_url: 'https://docs.bigmodel.cn/cn/api/introduction',
    protocol: 'openai', base_url: 'https://open.bigmodel.cn/api/paas/v4',
  },
  {
    id: 'minimax', name: 'MiniMax', website_url: 'https://platform.minimaxi.com',
    docs_url: 'https://platform.minimaxi.com/docs/api-reference/text-chat-openai',
    protocol: 'openai', base_url: 'https://api.minimaxi.com/v1',
  },
  {
    id: 'orcarouter', name: 'OrcaRouter', website_url: 'https://www.orcarouter.ai',
    docs_url: 'https://docs.orcarouter.ai',
    protocol: 'openai', base_url: 'https://api.orcarouter.ai',
  },
]

const norm = (u: string | null | undefined) => (u ?? '').trim().replace(/\/+$/, '').toLowerCase()

/** 渠道是否国内 ZCode:订阅 JWT 形态两个区域共用 kind=zcode,靠备注的
 * [国内] 前缀分域;bigmodel-plan 自带区域属性。 */
export const isDomestic = (p: ProviderDetail) =>
  p.channel_kind === 'bigmodel-plan' || (p.note ?? '').trim().startsWith('[国内]')

/** 与适配器 MiniMaxCodeAdapter 的 is_cn 同口径(备注 / 官网 / 地址含 minimax.cn)。 */
export const isCnMiniMax = (p: ProviderDetail) =>
  (p.note ?? '').includes('国内') ||
  (p.website_url ?? '').includes('minimax.cn') ||
  (p.openai_base_url ?? '').includes('minimax.cn') ||
  (p.anthropic_base_url ?? '').includes('minimax.cn')

/** 与适配器 KimiCodeAdapter 的 is_cn 同口径(备注含「国内」/ 官网或地址含 kimi.com);
 * 国际站是 api.kimi.ai,不匹配。口径不一致时手填的国内渠道会落进「其他」区块。 */
export const isCnKimi = (p: ProviderDetail) =>
  (p.note ?? '').includes('国内') ||
  (p.website_url ?? '').includes('kimi.com') ||
  (p.openai_base_url ?? '').includes('kimi.com') ||
  (p.anthropic_base_url ?? '').includes('kimi.com')

/** DeepSeek 预设有自己的 kind 之前建的渠道:按地址识别。 */
const isLegacyDeepSeek = (p: ProviderDetail) =>
  norm(p.openai_base_url) === DEEPSEEK.openai_base_url && !norm(p.anthropic_base_url)

export type SectionId = 'zcode-cn' | 'minimax-code-cn' | 'kimi-code-cn' | 'workbuddy' | 'qoder' | 'grok-build' | 'deepseek' | 'other' | 'custom'

/** 渠道归属的区块。每个渠道必有归属——旧实现里 WorkBuddy / Qoder、未带国内
 * 标记的 MiniMax 在哪一组都匹配不上,页面上直接看不见。 */
export function sectionOf(p: ProviderDetail): SectionId {
  const kind = (p.channel_kind ?? '').trim()
  if (kind === 'zcode') return isDomestic(p) ? 'zcode-cn' : 'other'
  if (kind === 'minimax-code') return isCnMiniMax(p) ? 'minimax-code-cn' : 'other'
  // Kimi Code 只有国内站有添加入口;国际站渠道(导入或接口建的)归「其他」
  if (kind === 'kimi-code') return isCnKimi(p) ? 'kimi-code-cn' : 'other'
  if (kind === 'workbuddy') return 'workbuddy'
  if (kind === 'qoder') return 'qoder'
  if (kind === 'grok-build') return 'grok-build'
  if (kind === 'deepseek' || (!kind && isLegacyDeepSeek(p))) return 'deepseek'
  if (!kind || kind === 'generic') return 'custom'
  // 国际区 ZCode / MiniMax / Kimi Code、两种 Coding Plan API Key、WorkBuddy / Qoder,
  // 以及更新版本二进制写入的未知类型:没有添加入口,但已有渠道要看得见、管得了。
  return 'other'
}

/** 列表里的类型标签。 */
export function typeLabel(p: ProviderDetail): string {
  const kind = (p.channel_kind ?? '').trim()
  if (!kind || kind === 'generic') return '自定义'
  if (kind === 'deepseek') return 'DeepSeek'
  if (kind === 'zcode') return isDomestic(p) ? 'ZCode 国内' : 'ZCode 国际'
  if (kind === 'minimax-code') return isCnMiniMax(p) ? 'MiniMax Code 国内' : 'MiniMax Code 国际'
  if (kind === 'kimi-code') return isCnKimi(p) ? 'Kimi Code 国内' : 'Kimi Code 国际'
  if (kind === 'workbuddy') return 'WorkBuddy 国内'
  if (kind === 'qoder') return 'Qoder 国内'
  if (kind === 'grok-build') return 'Grok Build'
  if (kind === 'zai-plan') return 'Z.ai Coding Plan'
  if (kind === 'bigmodel-plan') return 'BigModel Coding Plan'
  return kind
}

/** 编辑渠道时用哪个内置定义(没有专属定义的返回 null = 按通用表单编辑)。 */
export function builtinDefFor(p: ProviderDetail): BuiltinDef | null {
  return BUILTINS.find((d) => d.id === sectionOf(p)) ?? null
}
