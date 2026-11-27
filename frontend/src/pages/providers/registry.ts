// 渠道页的类型注册表:内置应用(ZCode 国内 / MiniMax Code 国内 / DeepSeek)各自
// 一个配置点,其余渠道走通用表单。全部是前端定义——服务端没有预设概念,建渠道
// 时这里定死的协议 / 地址 / 备注原样落库。
import type { ProviderDetail } from './types'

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
  onlineLogin?: 'zcode' | 'minimax'
  /** 区块工具栏的「领取闲时额度」:对区块内全部订阅渠道逐个领取 */
  claimAll?: boolean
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
  claimAll: true,
}

export const MINIMAX_CN: BuiltinDef = {
  id: 'minimax-code-cn',
  kind: 'minimax-code',
  label: 'MiniMax Code（国内）',
  desc: 'MiniMax Code·国内订阅:在线登录或粘贴 managed-login 的 access token',
  name: 'CN-MiniMax-Code',
  website_url: 'https://agent.minimax.cn',
  docs_url: 'https://github.com/MiniMax-AI/minimax-code',
  protocols: ['anthropic'],
  default_protocol: 'anthropic',
  openai_base_url: 'https://agent.minimax.cn/mavis/api/v1/llm/v1',
  anthropic_base_url: 'https://agent.minimax.cn/mavis/api/v1/llm/v1',
  keyPlaceholder: 'MiniMax Code managed-login 的 access token,每行一个',
  hint: '国内官方端点 agent.minimax.cn。API Key 填登录后的 access token,协议选 Anthropic。',
  note: '[国内] 手动添加',
  defaultModels: ['MiniMax-M3', 'MiniMax-M3.1-Flash', 'MiniMax-M2.7', 'MiniMax-M2.7-highspeed'],
  batchKeys: true,
  onlineLogin: 'minimax',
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
export const BUILTINS: readonly BuiltinDef[] = [ZCODE_CN, MINIMAX_CN, DEEPSEEK]

/** 待接入的内置应用:类型选择里可见,暂不能添加。 */
export const COMING_SOON: readonly { id: string; label: string; hint: string }[] = [
  { id: 'workbuddy', label: 'WorkBuddy', hint: '订阅协议尚未接入,待接入后开放' },
  { id: 'qoder', label: 'Qoder', hint: '订阅协议尚未接入,待接入后开放' },
]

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

/** DeepSeek 预设有自己的 kind 之前建的渠道:按地址识别。 */
const isLegacyDeepSeek = (p: ProviderDetail) =>
  norm(p.openai_base_url) === DEEPSEEK.openai_base_url && !norm(p.anthropic_base_url)

export type SectionId = 'zcode-cn' | 'minimax-code-cn' | 'deepseek' | 'other' | 'custom'

/** 渠道归属的区块。每个渠道必有归属——旧实现里 WorkBuddy / Qoder、未带国内
 * 标记的 MiniMax 在哪一组都匹配不上,页面上直接看不见。 */
export function sectionOf(p: ProviderDetail): SectionId {
  const kind = (p.channel_kind ?? '').trim()
  if (kind === 'zcode') return isDomestic(p) ? 'zcode-cn' : 'other'
  if (kind === 'minimax-code') return isCnMiniMax(p) ? 'minimax-code-cn' : 'other'
  if (kind === 'deepseek' || (!kind && isLegacyDeepSeek(p))) return 'deepseek'
  if (!kind || kind === 'generic') return 'custom'
  // 国际区 ZCode、两种 Coding Plan API Key、WorkBuddy / Qoder,以及更新版本
  // 二进制写入的未知类型:没有添加入口,但已有渠道要看得见、管得了。
  return 'other'
}

/** 列表里的类型标签。 */
export function typeLabel(p: ProviderDetail): string {
  const kind = (p.channel_kind ?? '').trim()
  if (!kind || kind === 'generic') return '自定义'
  if (kind === 'deepseek') return 'DeepSeek'
  if (kind === 'zcode') return isDomestic(p) ? 'ZCode 国内' : 'ZCode 国际'
  if (kind === 'minimax-code') return isCnMiniMax(p) ? 'MiniMax Code 国内' : 'MiniMax Code 国际'
  if (kind === 'zai-plan') return 'Z.ai Coding Plan'
  if (kind === 'bigmodel-plan') return 'BigModel Coding Plan'
  return kind
}

/** 编辑渠道时用哪个内置定义(没有专属定义的返回 null = 按通用表单编辑)。 */
export function builtinDefFor(p: ProviderDetail): BuiltinDef | null {
  return BUILTINS.find((d) => d.id === sectionOf(p)) ?? null
}
