// 侧栏布局:导航 + 用户区(core.js renderLayout 迁移;admin 项按角色显隐)
import { NavLink, useNavigate } from 'react-router-dom'
import {
  Activity, BookOpen, Coins, Gauge, Globe, KeyRound, ScrollText,
  Settings2, Users, Zap, Boxes,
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
    <div className="flex h-screen overflow-hidden">
      <aside className="flex w-[6.5rem] shrink-0 flex-col border-r border-border bg-card">
        <div className="flex items-center gap-1.5 px-3 py-4 border-b border-border">
          <div className="flex size-7 shrink-0 items-center justify-center rounded-md bg-primary text-primary-foreground">
            <Settings2 className="size-3.5" />
          </div>
          <div className="text-xs font-bold leading-tight">Aikun</div>
        </div>
        <nav className="flex-1 overflow-y-auto p-3 space-y-0.5">
          {NAV.filter((n) => !n.admin || isAdmin).map((n) => (
            <NavLink
              key={n.to}
              to={n.to}
              end={n.to === '/'}
              className={({ isActive }) =>
                `flex items-center gap-2 rounded-md px-3 py-2 text-sm transition-colors ${
                  // 选中项用 blue-700:primary 本身落在 primary/10 的底色上只有 4.49:1
                  isActive ? 'bg-primary/10 text-blue-700 font-medium' : 'text-muted-foreground hover:bg-muted hover:text-foreground'
                }`
              }
            >
              <n.icon className="size-4" />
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
