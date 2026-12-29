import { useEffect, useRef } from 'react'
import { NavLink, useLocation, useNavigate } from 'react-router-dom'
import { BookOpen, Boxes, Cable, ClipboardList, KeyRound, LayoutDashboard, LogOut, Menu, Network, Tags, Users, Wallet, X } from 'lucide-react'
import { useAuth } from '@/lib/auth'
import { sonnerToast } from '@/lib/toast'

export function Shell({ children }: { children: React.ReactNode }) {
  const { user, version, isAdmin, logout } = useAuth()
  const nav = useNavigate()
  const { pathname } = useLocation()
  const main = useRef<HTMLElement>(null)
  const menu = useRef<HTMLDialogElement>(null)
  const name = user?.display_name || user?.username || ''
  useEffect(() => { main.current?.scrollTo(0, 0); menu.current?.close() }, [pathname])
  const groups = [
    ['工作台', [
      ['/', isAdmin ? '运营总览' : '个人总览', LayoutDashboard],
      ['/providers', '渠道管理', Cable, true], ['/models', '模型管理', Boxes, true],
      ['/proxy-pool', '代理节点', Network, true], ['/logs', '请求日志', ClipboardList],
    ]],
    ['账户', [['/keys', '密钥管理', KeyRound], ['/wallet', '我的钱包', Wallet],
      ['/users', '用户管理', Users, true], ['/billing', '计费价格', Tags, true]]],
    ['帮助', [['/docs', '接入文档', BookOpen]]],
  ] as const
  const brand = <NavLink to="/" onClick={() => menu.current?.close()} className="flex items-center gap-2.5 text-[21px] font-bold tracking-tight">
    <svg width="32" height="32" viewBox="0 0 32 32" fill="none" aria-hidden>
      <rect width="32" height="32" rx="10" fill="#5748ed"/>
      <path d="M5 24 14 7h4l-9 17zM14 24l6-12 7 12h-5l-2-4-2 4z" fill="white"/>
    </svg>Aikun
  </NavLink>
  const sidebar = <div className="flex h-full flex-col overflow-y-auto bg-white px-4">
    <div className="flex items-center justify-between px-2 py-6">{brand}
      <button className="lg:hidden" aria-label="关闭菜单" onClick={() => menu.current?.close()}><X size={18}/></button>
    </div>
    <nav className="flex-1 space-y-7 pb-8 pt-2">{groups.map(([label, links]) =>
      <div key={label} className="space-y-1">
        <p className="px-3 pb-2 text-xs font-medium text-slate-400">{label}</p>
        {links.map(([to, text, Icon, admin]) => (!admin || isAdmin) && <NavLink key={to} to={to} end={to === '/'} onClick={() => menu.current?.close()}
          className={({ isActive }) => 'flex items-center gap-3 rounded-[10px] px-3 py-3 text-sm ' + (isActive ? 'bg-indigo-50 font-semibold text-indigo-700' : 'font-medium text-slate-600 hover:bg-slate-50')}>
          <Icon size={18} strokeWidth={1.8}/>{text}
        </NavLink>)}
      </div>)}</nav>
    <div className="flex items-center gap-2.5 border-t py-5">
      <span className="grid size-9 shrink-0 place-items-center rounded-full bg-violet-100 font-semibold text-violet-800">{name.slice(0,1).toUpperCase()}</span>
      <div className="min-w-0 flex-1 truncate text-sm font-semibold">{name}
        <div title={version ? "v" + version : undefined} className="mt-0.5 truncate text-xs font-normal text-muted-foreground">{isAdmin ? '管理员' : '用户'} {version && '· v' + version}</div>
      </div>
      <button title="退出登录" aria-label="退出登录" className="rounded-lg p-2 text-slate-500 hover:bg-muted" onClick={() => { menu.current?.close(); logout(); sonnerToast.success('已退出登录'); nav('/') }}><LogOut size={16}/></button>
    </div>
  </div>
  return <div className="flex h-dvh flex-col overflow-hidden bg-[#f6f7fb] text-slate-900 lg:flex-row">
    <aside className="hidden w-[202px] shrink-0 border-r lg:block 2xl:w-[226px]">{sidebar}</aside>
    <header className="flex items-center justify-between border-b bg-white px-4 py-3 lg:hidden">
      {brand}<button className="p-2" aria-label="菜单" onClick={() => menu.current?.showModal()}><Menu size={20}/></button>
    </header>
    <dialog ref={menu} onClick={e => { if (e.target === menu.current) menu.current?.close() }}
      className="m-0 h-dvh max-h-none w-64 p-0 backdrop:bg-slate-950/30">{sidebar}</dialog>
    <main ref={main} className="min-h-0 min-w-0 flex-1 overflow-y-auto p-4 sm:p-6 xl:p-8">
      <div className="mx-auto max-w-[1460px]">{children}</div>
    </main>
  </div>
}
