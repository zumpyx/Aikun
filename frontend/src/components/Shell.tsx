// 顶栏:和主页同一条玻璃标题栏。菜单在上,最右是头像,点开才看到名字和退出。
import { useEffect, useRef, useState } from 'react'
import { NavLink, useNavigate } from 'react-router-dom'
import { Menu, X } from 'lucide-react'
import { useAuth } from '@/lib/auth'
import { Button } from '@/components/ui/button'
import { sonnerToast } from '@/lib/toast'

const NAV = [
  { to: '/', label: '面板', admin: false },
  { to: '/wallet', label: '钱包', admin: false },
  { to: '/keys', label: '密钥', admin: false },
  { to: '/logs', label: '日志', admin: false },
  { to: '/docs', label: '文档', admin: false },
  { to: '/providers', label: '渠道', admin: true },
  { to: '/proxy-pool', label: '代理', admin: true },
  { to: '/models', label: '模型', admin: true },
  { to: '/users', label: '用户', admin: true },
  { to: '/billing', label: '价格', admin: true },
]

function Mark() {
  return (
    <svg width="22" height="22" viewBox="0 0 22 22" fill="none" aria-hidden className="shrink-0">
      <rect x="1" y="1" width="20" height="20" rx="5" stroke="currentColor" strokeWidth="1.75" />
      <path d="M6 11h10M11 6v10" stroke="currentColor" strokeWidth="1.75" />
    </svg>
  )
}

export function Shell({ children }: { children: React.ReactNode }) {
  const { user, version, isAdmin, logout } = useAuth()
  const nav = useNavigate()
  const [open, setOpen] = useState(false)
  const menuRef = useRef<HTMLDialogElement>(null)
  const popRef = useRef<HTMLDivElement>(null)
  const items = NAV.filter((n) => !n.admin || isAdmin)
  const name = user?.display_name || user?.username || ''
  const initial = name.trim().slice(0, 1).toUpperCase() || '?'

  useEffect(() => {
    if (!open) return
    const onKey = (e: KeyboardEvent) => { if (e.key === 'Escape') setOpen(false) }
    const onDown = (e: MouseEvent) => {
      if (popRef.current && !popRef.current.contains(e.target as Node)) setOpen(false)
    }
    window.addEventListener('keydown', onKey)
    window.addEventListener('mousedown', onDown)
    return () => {
      window.removeEventListener('keydown', onKey)
      window.removeEventListener('mousedown', onDown)
    }
  }, [open])

  const signOut = () => {
    setOpen(false)
    menuRef.current?.close()
    logout()
    sonnerToast.success('已退出登录')
    nav('/')
  }

  const linkCls = ({ isActive }: { isActive: boolean }) =>
    `inline-flex h-8 items-center rounded-lg px-2.5 text-[13.5px] font-medium ${
      isActive ? 'text-cobalt' : 'text-muted-foreground hover:text-foreground'
    }`

  return (
    <div className="flex h-screen flex-col overflow-hidden bg-background text-foreground">
      <div className="px-[clamp(8px,1.4vw,18px)] pt-[clamp(8px,1.4vw,18px)]">
        <header className="mx-auto flex h-14 max-w-[1240px] items-center gap-2 rounded-2xl border border-border bg-white/85 px-3 shadow-[0_1px_2px_rgb(0_0_0/0.04)] backdrop-blur-[14px]">
          <NavLink to="/" end className="flex items-center gap-2 text-[15px] font-semibold tracking-tight text-foreground">
            <Mark />
            Aikun
          </NavLink>
          <nav className="mx-1 hidden min-w-0 flex-1 items-center justify-center gap-0.5 overflow-x-auto lg:flex">
            {items.map((n) => (
              <NavLink key={n.to} to={n.to} end={n.to === '/'} className={linkCls}>{n.label}</NavLink>
            ))}
          </nav>
          <div className="relative ml-auto flex items-center gap-1.5" ref={popRef}>
            <button
              type="button"
              className="inline-flex size-[34px] items-center justify-center rounded-lg text-muted-foreground hover:bg-muted hover:text-foreground lg:hidden"
              aria-label="菜单"
              onClick={() => menuRef.current?.showModal()}
            >
              <Menu size={16} strokeWidth={1.75} />
            </button>
            <button
              type="button"
              className="flex size-8 items-center justify-center rounded-full border border-border bg-muted text-[13px] font-semibold text-foreground"
              aria-label="账号"
              aria-expanded={open}
              onClick={() => setOpen((v) => !v)}
            >
              {initial}
            </button>
            {open && (
              <div className="absolute right-0 top-11 z-50 w-52 rounded-2xl border border-border bg-card p-3 shadow-[0_18px_40px_-24px_rgb(15_23_42/0.18)]">
                <div className="truncate text-sm font-medium">{name}</div>
                {user?.username && user.username !== name && (
                  <div className="truncate text-xs text-muted-foreground">{user.username}</div>
                )}
                {version && <div className="mt-1 font-mono text-[11px] text-muted-foreground">v{version}</div>}
                <Button size="sm" className="mt-3 w-full" onClick={signOut}>退出登录</Button>
              </div>
            )}
          </div>
        </header>
      </div>
      <main className="min-h-0 min-w-0 flex-1 overflow-y-auto overflow-x-hidden p-6">{children}</main>

      <dialog
        ref={menuRef}
        className="ml-auto mr-0 h-screen w-full max-w-[360px] border-0 border-l border-border bg-card p-0 text-foreground backdrop:bg-[#0d0f12]/40"
        onClick={(e) => { if (e.target === menuRef.current) menuRef.current?.close() }}
      >
        <div className="flex items-center justify-between border-b border-border px-4 py-3">
          <span className="flex items-center gap-2 font-semibold"><Mark /> Aikun</span>
          <button type="button" className="inline-flex size-[34px] items-center justify-center rounded-lg hover:bg-muted" onClick={() => menuRef.current?.close()} aria-label="关闭">
            <X size={16} strokeWidth={1.75} />
          </button>
        </div>
        <nav className="flex flex-col p-3">
          {items.map((n) => (
            <NavLink
              key={n.to}
              to={n.to}
              end={n.to === '/'}
              onClick={() => menuRef.current?.close()}
              className={({ isActive }) =>
                `flex min-h-11 items-center rounded-lg px-3 text-[15px] ${isActive ? 'bg-muted font-medium text-cobalt' : 'text-foreground'}`
              }
            >
              {n.label}
            </NavLink>
          ))}
        </nav>
      </dialog>
    </div>
  )
}
