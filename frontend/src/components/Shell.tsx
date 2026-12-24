// 侧栏布局:导航 + 用户区(core.js renderLayout 迁移;admin 项按角色显隐)
import { NavLink, useNavigate } from 'react-router-dom'
import {
  Activity, BookOpen, Coins, Gauge, Globe, KeyRound, ScrollText,
  Users, Zap, Boxes,
} from 'lucide-react'
import { useAuth } from '@/lib/auth'
import { Button } from '@/components/ui/button'
import { sonnerToast } from '@/lib/toast'

const NAV = [
  { to: '/', label: '面板', icon: Gauge, admin: false },
  { to: '/wallet', label: '钱包', icon: Coins, admin: false },
  { to: '/keys', label: '密钥', icon: KeyRound, admin: false },
  { to: '/logs', label: '日志', icon: ScrollText, admin: false },
  { to: '/docs', label: '文档', icon: BookOpen, admin: false },
  { to: '/providers', label: '渠道', icon: Boxes, admin: true },
  { to: '/proxy-pool', label: '代理', icon: Globe, admin: true },
  { to: '/models', label: '模型', icon: Zap, admin: true },
  { to: '/users', label: '用户', icon: Users, admin: true },
  { to: '/billing', label: '价格', icon: Activity, admin: true },
]

export function Shell({ children }: { children: React.ReactNode }) {
  const { user, version, isAdmin, logout } = useAuth()
  const nav = useNavigate()
  return (
    // 整页固定一屏高、只让右侧主区滚动:外层用 min-h-screen 时,
    // 内容变长会把整个容器撑高,侧栏也跟着一起滚走。
    <div className="flex h-screen overflow-hidden bg-background text-foreground">
      <aside className="flex w-40 shrink-0 flex-col border-r border-border bg-card">
        <div className="flex items-center gap-2 border-b border-border px-3 py-4">
          <svg width="22" height="22" viewBox="0 0 22 22" fill="none" aria-hidden className="shrink-0 text-foreground">
            <rect x="1" y="1" width="20" height="20" rx="5" stroke="currentColor" strokeWidth="1.75" />
            <path d="M6 11h10M11 6v10" stroke="currentColor" strokeWidth="1.75" />
          </svg>
          <div className="text-[15px] font-semibold tracking-tight">Aikun</div>
        </div>
        <nav className="flex-1 space-y-0.5 overflow-y-auto p-2">
          {NAV.filter((n) => !n.admin || isAdmin).map((n) => (
            <NavLink
              key={n.to}
              to={n.to}
              end={n.to === '/'}
              className={({ isActive }) =>
                `flex items-center gap-2 rounded-lg px-2.5 py-2 text-[13.5px] transition-colors ${
                  isActive ? 'bg-muted font-medium text-cobalt' : 'text-muted-foreground hover:bg-muted hover:text-foreground'
                }`
              }
            >
              <n.icon className="size-4" strokeWidth={1.75} />
              {n.label}
            </NavLink>
          ))}
        </nav>
        <div className="border-t border-border px-4 py-3">
          <div className="mb-2 truncate text-center text-xs text-muted-foreground" title={user?.display_name || user?.username}>
            {user?.display_name || user?.username}
          </div>
          <Button
            variant="outline"
            size="sm"
            className="w-full px-2"
            onClick={() => {
              logout()
              sonnerToast.success('已退出登录')
              nav('/')
            }}
          >
            退出登录
          </Button>
          {version && <div className="mt-1.5 text-center text-xs leading-relaxed text-muted-foreground">v{version}</div>}
        </div>
      </aside>
      <main className="min-w-0 flex-1 overflow-y-auto overflow-x-hidden p-6">{children}</main>
    </div>
  )
}
